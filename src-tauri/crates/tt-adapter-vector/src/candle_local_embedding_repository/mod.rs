use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{
    OwnedRwLockReadGuard, OwnedRwLockWriteGuard, OwnedSemaphorePermit, RwLock, Semaphore,
};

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

/// Cancellation-safe concurrency gate and idle-unload controller for a lazily loaded resident model.
struct IdleModelSlot<T: Send + Sync + 'static> {
    loaded: Arc<RwLock<Option<T>>>,
    /// Serializes model loading and heavy CPU inference so peak RAM never multiplies,
    /// even if an awaiting request future is cancelled while blocking work is still running.
    gate: Arc<Semaphore>,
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
            gate: Arc::new(Semaphore::new(1)),
            active_requests: Arc::new(AtomicUsize::new(0)),
            activity_generation: Arc::new(AtomicU64::new(0)),
            idle_ttl,
            #[cfg(test)]
            on_unloaded: Arc::new(tokio::sync::Notify::new()),
        }
    }

    async fn acquire_gate(&self) -> Result<OwnedSemaphorePermit, DomainError> {
        Arc::clone(&self.gate).acquire_owned().await.map_err(|_| {
            DomainError::InternalError("Local embedding inference gate closed".to_string())
        })
    }

    /// Runs blocking CPU work while keeping BOTH the concurrency permit and the activity guard
    /// alive inside the blocking task itself until the blocking work genuinely exits.
    async fn run_gated_blocking<R, F>(
        permit: OwnedSemaphorePermit,
        activity: IdleActivityGuard<T>,
        work: F,
    ) -> Result<(R, OwnedSemaphorePermit, IdleActivityGuard<T>), tokio::task::JoinError>
    where
        R: Send + 'static,
        F: FnOnce() -> R + Send + 'static,
    {
        tokio::task::spawn_blocking(move || {
            let result = work();
            (result, permit, activity)
        })
        .await
    }

    /// Marks a request active and cancels any pending idle unload timer.
    /// Dropping the returned guard (including on future cancellation or blocking exit) reschedules
    /// idle unload once the last active request leaves.
    fn enter_activity(&self) -> IdleActivityGuard<T> {
        self.active_requests.fetch_add(1, Ordering::AcqRel);
        self.activity_generation.fetch_add(1, Ordering::AcqRel);
        IdleActivityGuard {
            loaded: Arc::clone(&self.loaded),
            active_requests: Arc::clone(&self.active_requests),
            activity_generation: Arc::clone(&self.activity_generation),
            idle_ttl: self.idle_ttl,
            runtime_handle: tokio::runtime::Handle::try_current().ok(),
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
    runtime_handle: Option<tokio::runtime::Handle>,
    #[cfg(test)]
    on_unloaded: Arc<tokio::sync::Notify>,
}

impl<T: Send + Sync + 'static> Drop for IdleActivityGuard<T> {
    fn drop(&mut self) {
        let prev = self.active_requests.fetch_sub(1, Ordering::AcqRel);
        if prev != 1 || self.idle_ttl.is_zero() {
            return;
        }
        let Some(handle) = tokio::runtime::Handle::try_current()
            .ok()
            .or_else(|| self.runtime_handle.clone())
        else {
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
    /// Coordinates single-flight loading, serialized blocking inference, and idle model unloading.
    slot: IdleModelSlot<LoadedModel>,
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
        }
    }

    async fn embedder(
        &self,
        model: LocalEmbeddingModel,
        permit: OwnedSemaphorePermit,
        activity: IdleActivityGuard<LoadedModel>,
    ) -> Result<
        (
            EmbedderGuard,
            OwnedSemaphorePermit,
            IdleActivityGuard<LoadedModel>,
        ),
        DomainError,
    > {
        let loaded = Arc::clone(&self.slot.loaded).read_owned().await;
        if let Ok(embedder) =
            OwnedRwLockReadGuard::try_map(loaded, |loaded| embedder_of(loaded, model))
        {
            return Ok((embedder, permit, activity));
        }

        let mut loaded = Arc::clone(&self.slot.loaded).write_owned().await;
        let (permit, activity) = if embedder_of(&loaded, model).is_none() {
            *loaded = None;
            let (embedder, permit, activity) = self.load(model, permit, activity).await?;
            *loaded = Some(LoadedModel { model, embedder });
            (permit, activity)
        } else {
            (permit, activity)
        };
        let guard = OwnedRwLockWriteGuard::downgrade_map(loaded, |loaded| {
            embedder_of(loaded, model).expect("the requested model is loaded")
        });
        Ok((guard, permit, activity))
    }

    async fn load(
        &self,
        model: LocalEmbeddingModel,
        permit: OwnedSemaphorePermit,
        activity: IdleActivityGuard<LoadedModel>,
    ) -> Result<
        (
            Embedder,
            OwnedSemaphorePermit,
            IdleActivityGuard<LoadedModel>,
        ),
        DomainError,
    > {
        let spec = ModelSpec::of(model);
        if let Err(error) = self.files.keep_only(&spec.files.all()).await {
            tracing::warn!(%error, "Local embedding model cache keeps stale files");
        }

        let [config, tokenizer, weights] = self.fetch(model, spec.files.all()).await?;
        let (loaded_result, permit, activity) =
            IdleModelSlot::run_gated_blocking(permit, activity, move || {
                Embedder::load(&spec, &config, &tokenizer, &weights)
            })
            .await
            .map_err(|error| {
                DomainError::InternalError(format!("Local embedding load task failed: {error}"))
            })?;
        let embedder = loaded_result.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to load local embedding model {}: {error}",
                model.id()
            ))
        })?;
        Ok((embedder, permit, activity))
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
        let activity = self.slot.enter_activity();
        let permit = self.slot.acquire_gate().await?;
        let (embedder, permit, activity) = self.embedder(model, permit, activity).await?;
        let (result, _permit, _activity) =
            IdleModelSlot::run_gated_blocking(permit, activity, move || {
                let output = texts
                    .iter()
                    .map(|text| embedder.embed(text, is_query))
                    .collect::<EmbeddingResult<Vec<_>>>();
                drop(embedder);
                output
            })
            .await
            .map_err(|error| {
                DomainError::InternalError(format!("Local embedding task failed: {error}"))
            })?;
        result.map_err(|error| {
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

        // Seed the resident model and hold the gate permit + activity + read guard inside blocking inference.
        let blocking_started = Arc::new(tokio::sync::Notify::new());
        let (tx, rx) = tokio::sync::oneshot::channel();

        let slot_bg = Arc::clone(&slot);
        let drops_bg = Arc::clone(&drops);
        let loads_bg = Arc::clone(&loads);
        let started_bg = Arc::clone(&blocking_started);

        let cancellable_request = tokio::spawn(async move {
            let activity = slot_bg.enter_activity();
            let permit = slot_bg.acquire_gate().await.unwrap();
            let model_guard = ensure_loaded(&slot_bg, &drops_bg, &loads_bg).await;
            let _ = IdleModelSlot::run_gated_blocking(permit, activity, move || {
                started_bg.notify_one();
                let _ = rx.blocking_recv();
                drop(model_guard);
            })
            .await;
        });

        blocking_started.notified().await;
        cancellable_request.abort();
        let _ = cancellable_request.await;
        // Blocking inference is still running, so both gate permit and activity stay held until exit.
        assert_eq!(slot.gate.available_permits(), 0);
        assert_eq!(slot.active_requests.load(Ordering::Acquire), 1);

        let unload_waiter = slot.on_unloaded.notified();
        let _ = tx.send(());
        tokio::time::timeout(Duration::from_secs(2), unload_waiter)
            .await
            .expect("cancelled request must still reschedule and complete idle unload after blocking exit");

        assert_eq!(slot.gate.available_permits(), 1);
        assert_eq!(slot.active_requests.load(Ordering::Acquire), 0);
        assert!(slot.loaded.read().await.is_none());
        assert_eq!(loads.load(Ordering::Acquire), 1);
        assert_eq!(drops.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn cancelled_inference_blocks_next_request_until_blocking_work_exits() {
        let slot = Arc::new(IdleModelSlot::<TrackedModel>::new(Duration::from_millis(
            25,
        )));
        let drops = Arc::new(AtomicUsize::new(0));
        let loads = Arc::new(AtomicUsize::new(0));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));

        // Pre-warm the resident model so both A and B take the shared-read inference path.
        {
            let _activity = slot.enter_activity();
            let _permit = slot.acquire_gate().await.unwrap();
            let _guard = ensure_loaded(&slot, &drops, &loads).await;
        }
        assert_eq!(loads.load(Ordering::Acquire), 1);

        let a_started = Arc::new(tokio::sync::Notify::new());
        let (release_a_tx, release_a_rx) = tokio::sync::oneshot::channel();
        let a_exited = Arc::new(AtomicUsize::new(0));

        let req_a = {
            let slot = Arc::clone(&slot);
            let drops = Arc::clone(&drops);
            let loads = Arc::clone(&loads);
            let in_flight = Arc::clone(&in_flight);
            let max_concurrent = Arc::clone(&max_concurrent);
            let a_started = Arc::clone(&a_started);
            let a_exited = Arc::clone(&a_exited);
            tokio::spawn(async move {
                let activity = slot.enter_activity();
                let permit = slot.acquire_gate().await.unwrap();
                let model_guard = ensure_loaded(&slot, &drops, &loads).await;
                let _ = IdleModelSlot::run_gated_blocking(permit, activity, move || {
                    let active = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
                    max_concurrent.fetch_max(active, Ordering::AcqRel);
                    a_started.notify_one();
                    let _ = release_a_rx.blocking_recv();
                    drop(model_guard);
                    a_exited.store(1, Ordering::Release);
                    in_flight.fetch_sub(1, Ordering::AcqRel);
                })
                .await;
            })
        };

        a_started.notified().await;
        // Cancel A's outer future while A is still blocked inside blocking inference.
        req_a.abort();
        let _ = req_a.await;
        assert_eq!(a_exited.load(Ordering::Acquire), 0);
        assert_eq!(slot.gate.available_permits(), 0);

        // Immediately start B on the same resident model; B must NOT enter blocking inference until A exits.
        let b_waiting = Arc::new(tokio::sync::Notify::new());
        let b_entered = Arc::new(AtomicUsize::new(0));
        let req_b = {
            let slot = Arc::clone(&slot);
            let drops = Arc::clone(&drops);
            let loads = Arc::clone(&loads);
            let in_flight = Arc::clone(&in_flight);
            let max_concurrent = Arc::clone(&max_concurrent);
            let b_waiting = Arc::clone(&b_waiting);
            let b_entered = Arc::clone(&b_entered);
            let a_exited = Arc::clone(&a_exited);
            tokio::spawn(async move {
                let activity = slot.enter_activity();
                b_waiting.notify_one();
                let permit = slot.acquire_gate().await.unwrap();
                let model_guard = ensure_loaded(&slot, &drops, &loads).await;
                let (saw_a_exited, _permit, _activity) =
                    IdleModelSlot::run_gated_blocking(permit, activity, move || {
                        let active = in_flight.fetch_add(1, Ordering::AcqRel) + 1;
                        max_concurrent.fetch_max(active, Ordering::AcqRel);
                        b_entered.store(1, Ordering::Release);
                        let exited = a_exited.load(Ordering::Acquire);
                        drop(model_guard);
                        in_flight.fetch_sub(1, Ordering::AcqRel);
                        exited
                    })
                    .await
                    .unwrap();
                saw_a_exited
            })
        };

        b_waiting.notified().await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(
            b_entered.load(Ordering::Acquire),
            0,
            "request B must remain blocked on Semaphore(1) while cancelled A is still in blocking inference"
        );
        assert_eq!(slot.gate.available_permits(), 0);
        assert_eq!(in_flight.load(Ordering::Acquire), 1);

        // Release A; B must now observe A fully exited, run exclusively, and complete cleanly.
        let unload_waiter = slot.on_unloaded.notified();
        release_a_tx.send(()).unwrap();
        let saw_a_exited = tokio::time::timeout(Duration::from_secs(2), req_b)
            .await
            .expect("request B completes after A exits")
            .unwrap();
        assert_eq!(saw_a_exited, 1);
        assert_eq!(b_entered.load(Ordering::Acquire), 1);
        assert_eq!(max_concurrent.load(Ordering::Acquire), 1);

        tokio::time::timeout(Duration::from_secs(2), unload_waiter)
            .await
            .expect("idle unload completes after B finishes");
        assert!(slot.loaded.read().await.is_none());
    }

    #[tokio::test]
    async fn cancelled_load_blocks_next_request_until_blocking_load_exits() {
        let slot = Arc::new(IdleModelSlot::<TrackedModel>::new(Duration::from_millis(
            25,
        )));
        let load_started = Arc::new(tokio::sync::Notify::new());
        let (release_load_tx, release_load_rx) = tokio::sync::oneshot::channel();
        let load_exited = Arc::new(AtomicUsize::new(0));

        let req_a = {
            let slot = Arc::clone(&slot);
            let load_started = Arc::clone(&load_started);
            let load_exited = Arc::clone(&load_exited);
            tokio::spawn(async move {
                let activity = slot.enter_activity();
                let permit = slot.acquire_gate().await.unwrap();
                let _ = IdleModelSlot::run_gated_blocking(permit, activity, move || {
                    load_started.notify_one();
                    let _ = release_load_rx.blocking_recv();
                    load_exited.store(1, Ordering::Release);
                })
                .await;
            })
        };

        load_started.notified().await;
        req_a.abort();
        let _ = req_a.await;
        assert_eq!(slot.gate.available_permits(), 0);

        let b_waiting = Arc::new(tokio::sync::Notify::new());
        let b_acquired = Arc::new(AtomicUsize::new(0));
        let req_b = {
            let slot = Arc::clone(&slot);
            let b_waiting = Arc::clone(&b_waiting);
            let b_acquired = Arc::clone(&b_acquired);
            let load_exited = Arc::clone(&load_exited);
            tokio::spawn(async move {
                let _activity = slot.enter_activity();
                b_waiting.notify_one();
                let _permit = slot.acquire_gate().await.unwrap();
                b_acquired.store(1, Ordering::Release);
                load_exited.load(Ordering::Acquire)
            })
        };

        b_waiting.notified().await;
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
        assert_eq!(b_acquired.load(Ordering::Acquire), 0);

        release_load_tx.send(()).unwrap();
        let saw_exited = tokio::time::timeout(Duration::from_secs(2), req_b)
            .await
            .expect("request B proceeds once detached load exits")
            .unwrap();
        assert_eq!(saw_exited, 1);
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
