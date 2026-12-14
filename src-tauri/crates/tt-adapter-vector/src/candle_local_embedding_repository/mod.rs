use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock, Semaphore};

use tt_adapter_http::{HttpClientPool, PinnedFile, PinnedFileCache};
use tt_domain::errors::DomainError;
use tt_ports::repositories::vector_repository::{
    LocalEmbeddingModel, LocalEmbeddingRepository, LocalEmbeddingRequest,
    LocalModelDownloadEventPublisher,
};

use embedder::Embedder;
use model_spec::ModelSpec;
use progress::DownloadProgress;

mod embedder;
mod gemma3;
mod layers;
mod model_spec;
mod modernbert;
mod progress;
mod qwen3;

/// Changing the truncation limit requires a new index profile for every affected model.
const MAX_TOKENS: usize = 8_192;
const DEFAULT_IDLE_UNLOAD_TTL: Duration = Duration::from_secs(300);

type EmbeddingResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

struct LoadedModel {
    model: LocalEmbeddingModel,
    embedder: Embedder,
}

type EmbedderGuard = OwnedRwLockReadGuard<Option<LoadedModel>, Embedder>;

/// Cancellation-safe idle-unload controller for a lazily loaded resident model.
struct IdleModelSlot<T: Send + Sync + 'static> {
    loaded: Arc<RwLock<Option<T>>>,
    active_requests: Arc<AtomicUsize>,
    activity_generation: Arc<AtomicU64>,
    idle_ttl: Duration,
    #[cfg(test)]
    on_unloaded: Arc<tokio::sync::Notify>,
}

impl<T: Send + Sync + 'static> IdleModelSlot<T> {
    fn new(idle_ttl: Duration) -> Self {
        Self {
            loaded: Arc::new(RwLock::new(None)),
            active_requests: Arc::new(AtomicUsize::new(0)),
            activity_generation: Arc::new(AtomicU64::new(0)),
            idle_ttl,
            #[cfg(test)]
            on_unloaded: Arc::new(tokio::sync::Notify::new()),
        }
    }

    /// Marks a request active and cancels any pending idle unload timer.
    /// Dropping the returned guard (including on future cancellation) reschedules idle unload
    /// once the last active request leaves.
    fn enter_activity(&self) -> IdleActivityGuard<T> {
        self.active_requests.fetch_add(1, Ordering::AcqRel);
        self.activity_generation.fetch_add(1, Ordering::AcqRel);
        IdleActivityGuard {
            loaded: Arc::clone(&self.loaded),
            active_requests: Arc::clone(&self.active_requests),
            activity_generation: Arc::clone(&self.activity_generation),
            idle_ttl: self.idle_ttl,
            #[cfg(test)]
            on_unloaded: Arc::clone(&self.on_unloaded),
        }
    }
}

struct IdleActivityGuard<T: Send + Sync + 'static> {
    loaded: Arc<RwLock<Option<T>>>,
    active_requests: Arc<AtomicUsize>,
    activity_generation: Arc<AtomicU64>,
    idle_ttl: Duration,
    #[cfg(test)]
    on_unloaded: Arc<tokio::sync::Notify>,
}

impl<T: Send + Sync + 'static> Drop for IdleActivityGuard<T> {
    fn drop(&mut self) {
        let prev = self.active_requests.fetch_sub(1, Ordering::AcqRel);
        if prev != 1 || self.idle_ttl.is_zero() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let expected_generation = self.activity_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let loaded = Arc::clone(&self.loaded);
        let active_requests = Arc::clone(&self.active_requests);
        let generation = Arc::clone(&self.activity_generation);
        let ttl = self.idle_ttl;
        #[cfg(test)]
        let on_unloaded = Arc::clone(&self.on_unloaded);

        handle.spawn(async move {
            tokio::time::sleep(ttl).await;
            if active_requests.load(Ordering::Acquire) != 0
                || generation.load(Ordering::Acquire) != expected_generation
            {
                return;
            }
            // Wait for any detached blocking inference read guard from a cancelled request to drain,
            // then re-verify no new activity started before dropping the resident model.
            let mut guard = loaded.write().await;
            if active_requests.load(Ordering::Acquire) == 0
                && generation.load(Ordering::Acquire) == expected_generation
                && guard.is_some()
            {
                *guard = None;
                tracing::info!("Unloaded idle local embedding model after {:?}", ttl);
                #[cfg(test)]
                on_unloaded.notify_waiters();
            }
        });
    }
}

pub struct CandleLocalEmbeddingRepository {
    files: PinnedFileCache,
    downloads: Arc<dyn LocalModelDownloadEventPublisher>,
    /// Inference holds a read guard until the blocking task finishes; only then can a switch or idle unload drop it.
    slot: IdleModelSlot<LoadedModel>,
    /// Serializes heavy CPU embedding inference to prevent concurrent peak RAM multiplication.
    inference_gate: Arc<Semaphore>,
}

impl CandleLocalEmbeddingRepository {
    pub fn new(
        cache_dir: PathBuf,
        http_clients: Arc<HttpClientPool>,
        downloads: Arc<dyn LocalModelDownloadEventPublisher>,
    ) -> Self {
        Self::with_idle_unload(cache_dir, http_clients, downloads, DEFAULT_IDLE_UNLOAD_TTL)
    }

    pub fn with_idle_unload(
        cache_dir: PathBuf,
        http_clients: Arc<HttpClientPool>,
        downloads: Arc<dyn LocalModelDownloadEventPublisher>,
        idle_ttl: Duration,
    ) -> Self {
        Self {
            files: PinnedFileCache::new(cache_dir, http_clients),
            downloads,
            slot: IdleModelSlot::new(idle_ttl),
            inference_gate: Arc::new(Semaphore::new(1)),
        }
    }

    async fn embedder(&self, model: LocalEmbeddingModel) -> Result<EmbedderGuard, DomainError> {
        let loaded = Arc::clone(&self.slot.loaded).read_owned().await;
        if let Ok(embedder) =
            OwnedRwLockReadGuard::try_map(loaded, |loaded| embedder_of(loaded, model))
        {
            return Ok(embedder);
        }

        let mut loaded = Arc::clone(&self.slot.loaded).write_owned().await;
        if embedder_of(&loaded, model).is_none() {
            *loaded = None;
            *loaded = Some(LoadedModel {
                model,
                embedder: self.load(model).await?,
            });
        }
        Ok(OwnedRwLockWriteGuard::downgrade_map(loaded, |loaded| {
            embedder_of(loaded, model).expect("the requested model is loaded")
        }))
    }

    async fn load(&self, model: LocalEmbeddingModel) -> Result<Embedder, DomainError> {
        let spec = ModelSpec::of(model);
        if let Err(error) = self.files.keep_only(&spec.files.all()).await {
            tracing::warn!(%error, "Local embedding model cache keeps stale files");
        }

        let [config, tokenizer, weights] = self.fetch(model, spec.files.all()).await?;
        tokio::task::spawn_blocking(move || Embedder::load(&spec, &config, &tokenizer, &weights))
            .await
            .map_err(|error| {
                DomainError::InternalError(format!("Local embedding load task failed: {error}"))
            })?
            .map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to load local embedding model {}: {error}",
                    model.id()
                ))
            })
    }

    async fn fetch<const N: usize>(
        &self,
        model: LocalEmbeddingModel,
        files: [PinnedFile; N],
    ) -> Result<[PathBuf; N], DomainError> {
        let total = files.iter().map(|file| file.size).sum();
        let mut progress = DownloadProgress::new(self.downloads.as_ref(), model, total);
        let mut paths = Vec::with_capacity(N);
        for file in files {
            paths.push(
                self.files
                    .get(file, |received| progress.receive(received))
                    .await?,
            );
            progress.complete(file.size);
        }
        Ok(paths.try_into().expect("one path for each file"))
    }
}

fn embedder_of(loaded: &Option<LoadedModel>, model: LocalEmbeddingModel) -> Option<&Embedder> {
    loaded
        .as_ref()
        .filter(|loaded| loaded.model == model)
        .map(|loaded| &loaded.embedder)
}

#[async_trait]
impl LocalEmbeddingRepository for CandleLocalEmbeddingRepository {
    async fn embed(&self, request: LocalEmbeddingRequest) -> Result<Vec<Vec<f32>>, DomainError> {
        let LocalEmbeddingRequest {
            model,
            texts,
            is_query,
        } = request;
        let _activity = self.slot.enter_activity();
        let _permit = self
            .inference_gate
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| {
                DomainError::InternalError("Local embedding inference gate closed".to_string())
            })?;
        let embedder = self.embedder(model).await?;
        tokio::task::spawn_blocking(move || {
            texts
                .iter()
                .map(|text| embedder.embed(text, is_query))
                .collect::<EmbeddingResult<Vec<_>>>()
        })
        .await
        .map_err(|error| {
            DomainError::InternalError(format!("Local embedding task failed: {error}"))
        })?
        .map_err(|error| {
            DomainError::InternalError(format!(
                "Local embedding inference failed for {}: {error}",
                model.id()
            ))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    struct TrackedModel {
        drops: Arc<AtomicUsize>,
    }

    impl Drop for TrackedModel {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::AcqRel);
        }
    }

    async fn ensure_loaded(
        slot: &IdleModelSlot<TrackedModel>,
        drops: &Arc<AtomicUsize>,
        loads: &Arc<AtomicUsize>,
    ) -> OwnedRwLockReadGuard<Option<TrackedModel>> {
        let read = Arc::clone(&slot.loaded).read_owned().await;
        if read.is_some() {
            return read;
        }
        drop(read);
        let mut write = Arc::clone(&slot.loaded).write_owned().await;
        if write.is_none() {
            loads.fetch_add(1, Ordering::AcqRel);
            *write = Some(TrackedModel {
                drops: Arc::clone(drops),
            });
        }
        write.downgrade()
    }

    #[tokio::test]
    async fn idle_slot_unloads_when_waiting_inference_future_is_cancelled() {
        let slot = Arc::new(IdleModelSlot::<TrackedModel>::new(Duration::from_millis(
            25,
        )));
        let drops = Arc::new(AtomicUsize::new(0));
        let loads = Arc::new(AtomicUsize::new(0));

        // Seed the resident model and hold a blocking-inference read guard while the outer request future is cancelled.
        let blocking_started = Arc::new(tokio::sync::Notify::new());
        let release_blocking = Arc::new(std::sync::Mutex::new(
            None::<tokio::sync::oneshot::Sender<()>>,
        ));
        let (tx, rx) = tokio::sync::oneshot::channel();
        *release_blocking.lock().unwrap() = Some(tx);

        let slot_bg = Arc::clone(&slot);
        let drops_bg = Arc::clone(&drops);
        let loads_bg = Arc::clone(&loads);
        let started_bg = Arc::clone(&blocking_started);

        let cancellable_request = tokio::spawn(async move {
            let _activity = slot_bg.enter_activity();
            let model_guard = ensure_loaded(&slot_bg, &drops_bg, &loads_bg).await;
            let _ = tokio::task::spawn_blocking(move || {
                started_bg.notify_one();
                let _ = rx.blocking_recv();
                drop(model_guard);
            })
            .await;
        });

        blocking_started.notified().await;
        // Cancel the request future while blocking inference still holds the read guard!
        cancellable_request.abort();
        let _ = cancellable_request.await;
        assert_eq!(slot.active_requests.load(Ordering::Acquire), 0);

        // Even if the idle TTL elapses before the detached blocking task finishes, releasing it must let unload complete.
        let unload_waiter = slot.on_unloaded.notified();
        if let Some(tx) = release_blocking.lock().unwrap().take() {
            let _ = tx.send(());
        }
        tokio::time::timeout(Duration::from_secs(2), unload_waiter)
            .await
            .expect("cancelled request must still reschedule and complete idle unload");

        assert!(slot.loaded.read().await.is_none());
        assert_eq!(loads.load(Ordering::Acquire), 1);
        assert_eq!(drops.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn idle_slot_supports_concurrent_reload_after_unload() {
        let slot = Arc::new(IdleModelSlot::<TrackedModel>::new(Duration::from_millis(
            20,
        )));
        let drops = Arc::new(AtomicUsize::new(0));
        let loads = Arc::new(AtomicUsize::new(0));

        {
            let _activity = slot.enter_activity();
            let _guard = ensure_loaded(&slot, &drops, &loads).await;
        }
        tokio::time::timeout(Duration::from_secs(2), slot.on_unloaded.notified())
            .await
            .expect("first idle unload completes");
        assert!(slot.loaded.read().await.is_none());
        assert_eq!(drops.load(Ordering::Acquire), 1);

        // Launch 8 concurrent reloaders after unload; only one load occurs and model stays live while active.
        let barrier = Arc::new(tokio::sync::Barrier::new(8));
        let mut tasks = Vec::new();
        for _ in 0..8 {
            let slot = Arc::clone(&slot);
            let drops = Arc::clone(&drops);
            let loads = Arc::clone(&loads);
            let barrier = Arc::clone(&barrier);
            tasks.push(tokio::spawn(async move {
                barrier.wait().await;
                let _activity = slot.enter_activity();
                let guard = ensure_loaded(&slot, &drops, &loads).await;
                assert!(guard.is_some());
            }));
        }
        for task in tasks {
            task.await.unwrap();
        }
        assert_eq!(loads.load(Ordering::Acquire), 2);

        tokio::time::timeout(Duration::from_secs(2), slot.on_unloaded.notified())
            .await
            .expect("second idle unload completes");
        assert!(slot.loaded.read().await.is_none());
        assert_eq!(drops.load(Ordering::Acquire), 2);
    }
}
