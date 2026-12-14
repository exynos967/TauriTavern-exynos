use std::error::Error;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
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

pub struct CandleLocalEmbeddingRepository {
    files: PinnedFileCache,
    downloads: Arc<dyn LocalModelDownloadEventPublisher>,
    /// Inference holds a read guard until the blocking task finishes; only then can a switch unload it.
    loaded: Arc<RwLock<Option<LoadedModel>>>,
    /// Serializes heavy CPU embedding inference to prevent concurrent peak RAM multiplication.
    inference_gate: Arc<Semaphore>,
    idle_ttl: Duration,
    activity_generation: Arc<AtomicU64>,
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
            loaded: Arc::new(RwLock::new(None)),
            inference_gate: Arc::new(Semaphore::new(1)),
            idle_ttl,
            activity_generation: Arc::new(AtomicU64::new(0)),
        }
    }

    fn schedule_idle_unload(&self) {
        if self.idle_ttl.is_zero() {
            return;
        }
        let expected_generation = self.activity_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let loaded = Arc::clone(&self.loaded);
        let generation = Arc::clone(&self.activity_generation);
        let ttl = self.idle_ttl;
        tokio::spawn(async move {
            tokio::time::sleep(ttl).await;
            if generation.load(Ordering::Acquire) != expected_generation {
                return;
            }
            if let Ok(mut guard) = loaded.try_write()
                && generation.load(Ordering::Acquire) == expected_generation
                && guard.is_some()
            {
                *guard = None;
                tracing::info!("Unloaded idle local embedding model after {:?}", ttl);
            }
        });
    }

    async fn embedder(&self, model: LocalEmbeddingModel) -> Result<EmbedderGuard, DomainError> {
        let loaded = Arc::clone(&self.loaded).read_owned().await;
        if let Ok(embedder) =
            OwnedRwLockReadGuard::try_map(loaded, |loaded| embedder_of(loaded, model))
        {
            return Ok(embedder);
        }

        let mut loaded = Arc::clone(&self.loaded).write_owned().await;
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
        self.activity_generation.fetch_add(1, Ordering::AcqRel);
        let _permit = self
            .inference_gate
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| {
                DomainError::InternalError("Local embedding inference gate closed".to_string())
            })?;
        let embedder = self.embedder(model).await?;
        let result = tokio::task::spawn_blocking(move || {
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
        });
        self.schedule_idle_unload();
        result
    }
}
