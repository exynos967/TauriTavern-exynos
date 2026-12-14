use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{self, Cursor, ErrorKind, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{
    Arc, Condvar, Mutex as StdMutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use brotli_decompressor::Decompressor;
use flate2::read::GzDecoder;
use miktik::{
    ARTIFACT_VERSION, Framing, Model, Source, Tokenizer, TokenizerError, TokenizerRegistry,
};
use serde_json::Value;
use tokio::sync::{Notify, OnceCell};

use tt_adapter_http::{HttpClientPool, PinnedFile, PinnedFileCache};
use tt_domain::errors::DomainError;
use tt_ports::repositories::tokenizer_repository::{Estimated, TokenizerRepository};

// The bundled sources and their origins are listed in resources/tokenizers/NOTICE.md.
const CLAUDE_JSON_BROTLI: &[u8] = include_bytes!("../../../resources/tokenizers/claude.json.br");
const DEEPSEEK_JSON_BROTLI: &[u8] =
    include_bytes!("../../../resources/tokenizers/deepseek.json.br");
const GEMMA3_MODEL_BROTLI: &[u8] = include_bytes!("../../../resources/tokenizers/gemma3.model.br");
const GLM_JSON_BROTLI: &[u8] = include_bytes!("../../../resources/tokenizers/glm.json.br");
const KIMI_TIKTOKEN_BROTLI: &[u8] =
    include_bytes!("../../../resources/tokenizers/kimi.tiktoken.br");
const QWEN2_JSON_BROTLI: &[u8] = include_bytes!("../../../resources/tokenizers/qwen2.json.br");
const QWEN3_5_JSON_BROTLI: &[u8] = include_bytes!("../../../resources/tokenizers/qwen3.5.json.br");

const BROTLI_BUFFER_BYTES: usize = 64 * 1024;
const SOURCES_DIR: &str = "sources";

macro_rules! sillytavern {
    ($file:literal) => {
        concat!(
            "https://raw.githubusercontent.com/SillyTavern/SillyTavern/7e8663cd9c184a550b37238218bdd32c6efc68e9/src/tokenizers/",
            $file
        )
    };
}
macro_rules! sillytavern_tokenizers {
    ($file:literal) => {
        concat!(
            "https://raw.githubusercontent.com/SillyTavern/SillyTavern-Tokenizers/798bcd823dfd04227a79b487e1cf29e6de9aaece/",
            $file
        )
    };
}

/// Counts names MikTik resolves to no model, and estimates for models whose source cannot be
/// downloaded.
const FALLBACK_TOKENIZER: &str = "gpt-4o";
/// How long estimates use the fallback tokenizer after a source could not be downloaded, before
/// the next preparation downloads it again.
const DOWNLOAD_RETRY_AFTER: Duration = Duration::from_secs(10 * 60);
/// The tokens SillyTavern's message count adds for the reply to every request, whatever the
/// model's own reply primer: its frontend takes two of them off each message it counts on its own,
/// so a message counts its framing and one token more.
const SILLYTAVERN_REPLY_TOKENS: usize = 3;
/// The bytes of segment text whose estimates each tokenizer keeps.
const SEGMENT_CACHE_BYTES: usize = 2 * 1024 * 1024;
/// Maximum number of compiled tokenizers kept resident in memory simultaneously; least-recently
/// used entries demote to `Evicted` and reload from their on-disk `.mtk` artifact on demand.
const MAX_RESIDENT_TOKENIZERS: usize = 2;
/// How long an unused resident tokenizer stays in RAM before demoting to `Evicted`.
const DEFAULT_IDLE_UNLOAD_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Clone, Copy)]
enum ResourceCompression {
    None,
    Gzip,
    Brotli,
}

#[derive(Clone, Copy)]
enum SourceOrigin {
    /// An OpenAI encoding built into MikTik.
    Builtin,
    /// Brotli-compressed source bytes.
    Bundled(&'static [u8]),
    /// The digest covers the downloaded bytes before decompression.
    Remote {
        file: PinnedFile,
        compression: ResourceCompression,
    },
}

/// Where a model's tokenizer comes from.
#[derive(Clone, Copy)]
struct TokenizerSource {
    /// The encoding's name, or the source's file name. A model's artifact is named after its
    /// source, so a source under a new name makes the old artifact stale.
    name: &'static str,
    origin: SourceOrigin,
}

enum TokenizerState {
    Ready {
        tokenizer: Arc<Tokenizer>,
        last_used_tick: AtomicU64,
        last_used_epoch_ms: AtomicU64,
    },
    /// Previously prepared and persisted to disk as `.mtk`, evicted from RAM to cap resident
    /// memory. Subsequent calls reload the artifact on demand without re-downloading.
    Evicted,
    /// The source could not be downloaded: until `retry_at`, estimates use the fallback tokenizer
    /// and exact methods fail with `error`.
    Unavailable { error: String, retry_at: Instant },
}

/// Why a tokenizer could not be prepared.
enum PrepareError {
    /// Its source could not be downloaded, or arrived with another SHA-256.
    Download(DomainError),
    Other(DomainError),
}

impl From<DomainError> for PrepareError {
    fn from(error: DomainError) -> Self {
        Self::Other(error)
    }
}

/// Single-flight coordinator shared by both async `ensure_model_ready` and sync `reload_evicted`
/// for the same model id so artifact compilation, atomic publication, and corrupt-file cleanup
/// never race or load a large vocabulary twice concurrently.
struct ModelLoadCoord {
    busy: StdMutex<bool>,
    sync_waiter: Condvar,
    async_waiter: Notify,
    #[cfg(test)]
    waiter_parked: Arc<Notify>,
}

struct ModelLoadGuard<'a> {
    coord: &'a ModelLoadCoord,
}

impl ModelLoadCoord {
    fn new() -> Self {
        Self {
            busy: StdMutex::new(false),
            sync_waiter: Condvar::new(),
            async_waiter: Notify::new(),
            #[cfg(test)]
            waiter_parked: Arc::new(Notify::new()),
        }
    }

    fn acquire_sync(&self) -> ModelLoadGuard<'_> {
        let mut busy = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
        while *busy {
            #[cfg(test)]
            self.waiter_parked.notify_waiters();
            busy = self
                .sync_waiter
                .wait(busy)
                .unwrap_or_else(PoisonError::into_inner);
        }
        *busy = true;
        ModelLoadGuard { coord: self }
    }

    async fn acquire_async(&self) -> ModelLoadGuard<'_> {
        loop {
            let notified = self.async_waiter.notified();
            tokio::pin!(notified);
            {
                let mut busy = self.busy.lock().unwrap_or_else(PoisonError::into_inner);
                if !*busy {
                    *busy = true;
                    return ModelLoadGuard { coord: self };
                }
                // Register in Notify's waiter list while holding `busy` to prevent lost wakeups.
                notified.as_mut().enable();
                #[cfg(test)]
                self.waiter_parked.notify_waiters();
            }
            notified.await;
        }
    }
}

impl Drop for ModelLoadGuard<'_> {
    fn drop(&mut self) {
        let mut busy = self
            .coord
            .busy
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        *busy = false;
        self.coord.sync_waiter.notify_one();
        self.coord.async_waiter.notify_waiters();
    }
}

#[cfg(test)]
struct TestInterleaveHooks {
    async_locked: Option<(Arc<Notify>, Arc<Notify>)>,
    sync_locked: Option<(Arc<std::sync::Barrier>, Arc<std::sync::Barrier>)>,
}

/// Tokenizers from MikTik, kept as artifacts in the cache directory.
///
/// A model's tokenizer is compiled from its source once, written as an artifact, and loaded from
/// the artifact from then on: in milliseconds, and holding only what estimates need until an
/// exact method first runs.
pub struct MiktikTokenizerRepository {
    cache_dir: PathBuf,
    sources: PinnedFileCache,
    /// Each model's tokenizer by model id, once its preparation finished.
    states: Arc<RwLock<HashMap<&'static str, TokenizerState>>>,
    /// One coordinator per model id shared by async preparation and sync evicted reloads.
    model_loads: HashMap<&'static str, ModelLoadCoord>,
    /// Set once stale files were removed from the cache, before the first preparation.
    swept: OnceCell<()>,
    created_at: Instant,
    access_tick: AtomicU64,
    idle_ttl: Duration,
    sweep_scheduled: Arc<AtomicBool>,
    runtime_handle: StdMutex<Option<tokio::runtime::Handle>>,
    #[cfg(test)]
    idle_evicted_notify: Arc<Notify>,
    #[cfg(test)]
    load_invocations: Arc<std::sync::atomic::AtomicUsize>,
    #[cfg(test)]
    test_hooks: StdMutex<Option<TestInterleaveHooks>>,
}

impl MiktikTokenizerRepository {
    pub fn new(cache_dir: PathBuf, http_clients: Arc<HttpClientPool>) -> Self {
        Self::with_idle_unload(cache_dir, http_clients, DEFAULT_IDLE_UNLOAD_TTL)
    }

    pub fn with_idle_unload(
        cache_dir: PathBuf,
        http_clients: Arc<HttpClientPool>,
        idle_ttl: Duration,
    ) -> Self {
        Self {
            sources: PinnedFileCache::new(cache_dir.join(SOURCES_DIR), http_clients),
            cache_dir,
            states: Arc::new(RwLock::new(HashMap::new())),
            model_loads: Model::all()
                .iter()
                .map(|model| (model.id(), ModelLoadCoord::new()))
                .collect(),
            swept: OnceCell::new(),
            created_at: Instant::now(),
            access_tick: AtomicU64::new(1),
            idle_ttl,
            sweep_scheduled: Arc::new(AtomicBool::new(false)),
            runtime_handle: StdMutex::new(tokio::runtime::Handle::try_current().ok()),
            #[cfg(test)]
            idle_evicted_notify: Arc::new(Notify::new()),
            #[cfg(test)]
            load_invocations: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            #[cfg(test)]
            test_hooks: StdMutex::new(None),
        }
    }

    fn capture_runtime_handle(&self) {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let mut slot = self
                .runtime_handle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *slot = Some(handle);
        }
    }

    fn runtime_handle(&self) -> Option<tokio::runtime::Handle> {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let mut slot = self
                .runtime_handle
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *slot = Some(handle.clone());
            return Some(handle);
        }
        self.runtime_handle
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.created_at.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn next_access_tick(&self) -> u64 {
        self.access_tick.fetch_add(1, Ordering::Relaxed)
    }

    fn touch_ready(&self, last_used_tick: &AtomicU64, last_used_epoch_ms: &AtomicU64) {
        last_used_tick.store(self.next_access_tick(), Ordering::Relaxed);
        last_used_epoch_ms.store(self.elapsed_ms(), Ordering::Relaxed);
    }

    fn schedule_idle_sweep(&self) {
        if self.idle_ttl.is_zero() {
            return;
        }
        let Some(handle) = self.runtime_handle() else {
            return;
        };
        if self
            .sweep_scheduled
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }

        let states = Arc::clone(&self.states);
        let sweep_scheduled = Arc::clone(&self.sweep_scheduled);
        let created_at = self.created_at;
        let idle_ttl = self.idle_ttl;
        let ttl_ms = u64::try_from(idle_ttl.as_millis()).unwrap_or(u64::MAX);
        #[cfg(test)]
        let idle_evicted_notify = Arc::clone(&self.idle_evicted_notify);

        handle.spawn(async move {
            let mut next_sleep = idle_ttl;
            loop {
                tokio::time::sleep(next_sleep).await;
                let now_ms = u64::try_from(created_at.elapsed().as_millis()).unwrap_or(u64::MAX);
                let (evicted_any, earliest_remaining_ms) = {
                    let mut guard = states.write().unwrap_or_else(PoisonError::into_inner);
                    let mut expired_ids = Vec::new();
                    let mut min_remaining: Option<u64> = None;
                    for (&id, state) in guard.iter() {
                        if let TokenizerState::Ready {
                            last_used_epoch_ms, ..
                        } = state
                        {
                            let used_ms = last_used_epoch_ms.load(Ordering::Relaxed);
                            let idle_for = now_ms.saturating_sub(used_ms);
                            if idle_for >= ttl_ms {
                                expired_ids.push(id);
                            } else {
                                let remaining = ttl_ms.saturating_sub(idle_for);
                                min_remaining = Some(match min_remaining {
                                    Some(prev) => prev.min(remaining),
                                    None => remaining,
                                });
                            }
                        }
                    }
                    let evicted = !expired_ids.is_empty();
                    for id in expired_ids {
                        guard.insert(id, TokenizerState::Evicted);
                    }
                    (evicted, min_remaining)
                };

                #[cfg(test)]
                if evicted_any {
                    idle_evicted_notify.notify_waiters();
                }
                let _ = evicted_any;

                if let Some(remaining_ms) = earliest_remaining_ms {
                    next_sleep = Duration::from_millis(remaining_ms.max(1));
                    continue;
                }

                sweep_scheduled.store(false, Ordering::Release);
                // Re-check once after clearing the flag in case a model was inserted concurrently.
                let has_ready = {
                    let guard = states.read().unwrap_or_else(PoisonError::into_inner);
                    guard
                        .values()
                        .any(|state| matches!(state, TokenizerState::Ready { .. }))
                };
                if has_ready
                    && sweep_scheduled
                        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
                        .is_ok()
                {
                    next_sleep = idle_ttl;
                    continue;
                }
                break;
            }
        });
    }

    /// Evicts any resident tokenizers idle for at least `self.idle_ttl` synchronously.
    pub fn evict_idle_now(&self) -> usize {
        if self.idle_ttl.is_zero() {
            return 0;
        }
        let now_ms = self.elapsed_ms();
        let ttl_ms = u64::try_from(self.idle_ttl.as_millis()).unwrap_or(u64::MAX);
        let mut states = self.write_states();
        let expired: Vec<&'static str> = states
            .iter()
            .filter_map(|(&id, state)| match state {
                TokenizerState::Ready {
                    last_used_epoch_ms, ..
                } if now_ms.saturating_sub(last_used_epoch_ms.load(Ordering::Relaxed))
                    >= ttl_ms =>
                {
                    Some(id)
                }
                _ => None,
            })
            .collect();
        let count = expired.len();
        for id in expired {
            states.insert(id, TokenizerState::Evicted);
        }
        count
    }

    fn resolve(name: &str) -> &'static Model {
        Model::resolve(name).unwrap_or_else(Self::fallback)
    }

    fn fallback() -> &'static Model {
        Model::resolve(FALLBACK_TOKENIZER)
            .expect("the fallback tokenizer is a row of MikTik's model table")
    }

    fn source(model: &Model) -> Option<TokenizerSource> {
        let encoding = match model.source() {
            Source::Builtin(encoding) => encoding,
            Source::Registered(_) => return Self::registered_source(model.id()),
        };
        Some(TokenizerSource {
            name: encoding.name(),
            origin: SourceOrigin::Builtin,
        })
    }

    fn registered_source(id: &str) -> Option<TokenizerSource> {
        let bundled = |name, bytes| (name, SourceOrigin::Bundled(bytes));
        let remote = |name, urls: &'static [&'static str], compression, sha256, size| {
            (
                name,
                SourceOrigin::Remote {
                    file: PinnedFile { sha256, size, urls },
                    compression,
                },
            )
        };
        let (name, origin) = match id {
            "claude" => bundled("claude.json", CLAUDE_JSON_BROTLI),
            "deepseek" => bundled("deepseek.json", DEEPSEEK_JSON_BROTLI),
            "gemini" | "gemma" => bundled("gemma3.model", GEMMA3_MODEL_BROTLI),
            "kimi" | "kimi-k3" => bundled("kimi.tiktoken", KIMI_TIKTOKEN_BROTLI),
            "qwen2" => bundled("qwen2.json", QWEN2_JSON_BROTLI),
            "qwen3.5" => bundled("qwen3.5.json", QWEN3_5_JSON_BROTLI),
            "glm" => bundled("glm.json", GLM_JSON_BROTLI),
            // Download at runtime to avoid redistributing the tokenizer under MiniMax's license.
            "minimax" => remote(
                "minimax.json",
                &[
                    "https://huggingface.co/MiniMaxAI/MiniMax-M3/resolve/8f11016727d9e05be3ca12d45ce8ad88ccb2bafe/tokenizer.json",
                    "https://modelscope.cn/models/MiniMax/MiniMax-M3/resolve/4b6f7c82f6bb10ca1abeae6edaf97168ec8ae6f3/tokenizer.json",
                ],
                ResourceCompression::None,
                "bb1f1626cf01448f1e3b6036d0a061ffc66c91d9046aada14ea23a5441b5ad6e",
                9_731_500,
            ),
            "llama3" => remote(
                "llama3.json",
                &[sillytavern!("llama3.json")],
                ResourceCompression::None,
                "7a413fb6f10a3e285a400d7cc9b8959c32116caf81ba8a60a4ec26b9aca2bd25",
                6_082_250,
            ),
            "llama" => remote(
                "llama.model",
                &[sillytavern!("llama.model")],
                ResourceCompression::None,
                "9e556afd44213b6bd1be2b850ebbbd98f5481437a8021afaf58ee7fb1818d347",
                499_723,
            ),
            "mistral" => remote(
                "mistral.model",
                &[sillytavern!("mistral.model")],
                ResourceCompression::None,
                "dadfd56d766715c61d2ef780a525ab43b8e6da4de6865bda3d95fdef5e134055",
                493_443,
            ),
            "yi" => remote(
                "yi.model",
                &[sillytavern!("yi.model")],
                ResourceCompression::None,
                "386c49cf943d71aa110361135338c50e38beeff0a66593480421f37b319e1a39",
                1_033_105,
            ),
            "jamba" => remote(
                "jamba.model",
                &[sillytavern!("jamba.model")],
                ResourceCompression::None,
                "8b0df4fb43262c452ef37061951a06df4c63ca191d02a60ea08f14428af24376",
                1_124_714,
            ),
            "nerdstash" => remote(
                "nerdstash.model",
                &[sillytavern!("nerdstash.model")],
                ResourceCompression::None,
                "578fa0ed4d6dbee435f21d7f7a741506d09cdd93cce241008abf725407cbdb41",
                1_033_724,
            ),
            "nerdstash_v2" => remote(
                "nerdstash_v2.model",
                &[sillytavern!("nerdstash_v2.model")],
                ResourceCompression::None,
                "005ad680b10f1abd406bdb0ca9c6a5d83fc1f6e0a855bdd1942c1ceab1fb47ab",
                1_033_744,
            ),
            "command-r" => remote(
                "command-r.json",
                &[sillytavern_tokenizers!("command-r.json.gz")],
                ResourceCompression::Gzip,
                "132fc87df0e48b604b0888c2519f920f63757b9a85d74be698f3a1851d840007",
                3_688_933,
            ),
            "command-a" => remote(
                "command-a.json",
                &[sillytavern_tokenizers!("command-a.json.gz")],
                ResourceCompression::Gzip,
                "cb15a5c52a21d51f342cc47360285715364a1cf60eedc078e1f97dd9f0c16e0c",
                3_689_028,
            ),
            "nemo" => remote(
                "nemo.json",
                &[sillytavern_tokenizers!("nemo.json.gz")],
                ResourceCompression::Gzip,
                "97bb0b00f9c33bd9919283325eca46213c0aa991e984ea6799203d2872a63086",
                2_345_925,
            ),
            _ => return None,
        };
        Some(TokenizerSource { name, origin })
    }

    fn artifact_path(&self, model: &Model, source: TokenizerSource) -> PathBuf {
        self.cache_dir
            .join("compiled")
            .join(format!("v{ARTIFACT_VERSION}"))
            .join(format!("{}-{}.mtk", model.id(), source.name))
    }

    fn read_states(&self) -> RwLockReadGuard<'_, HashMap<&'static str, TokenizerState>> {
        // Entries are only inserted or removed whole, so the map is valid after a panic.
        self.states.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn write_states(&self) -> RwLockWriteGuard<'_, HashMap<&'static str, TokenizerState>> {
        self.states.write().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether estimates for `model` need no preparation now.
    /// Evicted models return `false` so `ensure_model_ready` routes through `prepare()`,
    /// seamlessly reloading intact `.mtk` artifacts or rebuilding missing/corrupt ones.
    fn is_settled(&self, model: &Model) -> bool {
        let states = self.read_states();
        match states.get(model.id()) {
            Some(TokenizerState::Ready { .. }) => true,
            Some(TokenizerState::Unavailable { retry_at, .. }) => {
                Instant::now() < *retry_at
                    && matches!(
                        states.get(Self::fallback().id()),
                        Some(TokenizerState::Ready { .. })
                    )
            }
            Some(TokenizerState::Evicted) | None => false,
        }
    }

    fn insert_ready_and_enforce_cap(&self, model_id: &'static str, tokenizer: Arc<Tokenizer>) {
        let now_ms = self.elapsed_ms();
        let tick = self.next_access_tick();
        {
            let mut states = self.write_states();
            states.insert(
                model_id,
                TokenizerState::Ready {
                    tokenizer,
                    last_used_tick: AtomicU64::new(tick),
                    last_used_epoch_ms: AtomicU64::new(now_ms),
                },
            );
            let ready_count = states
                .values()
                .filter(|state| matches!(state, TokenizerState::Ready { .. }))
                .count();
            if ready_count > MAX_RESIDENT_TOKENIZERS {
                let mut to_evict = ready_count - MAX_RESIDENT_TOKENIZERS;
                while to_evict > 0 {
                    let victim = states
                        .iter()
                        .filter(|(id, state)| {
                            **id != model_id && matches!(state, TokenizerState::Ready { .. })
                        })
                        .min_by_key(|(_, state)| match state {
                            TokenizerState::Ready { last_used_tick, .. } => {
                                last_used_tick.load(Ordering::Relaxed)
                            }
                            _ => u64::MAX,
                        })
                        .map(|(id, _)| *id);
                    let Some(victim_id) = victim else {
                        break;
                    };
                    states.insert(victim_id, TokenizerState::Evicted);
                    to_evict -= 1;
                }
            }
        }
        self.schedule_idle_sweep();
    }

    #[cfg(test)]
    fn fire_sync_locked_hook(&self) {
        let pair = self
            .test_hooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|hooks| hooks.sync_locked.clone());
        if let Some((entered, release)) = pair {
            entered.wait();
            release.wait();
        }
    }

    #[cfg(test)]
    async fn fire_async_locked_hook(&self) {
        let pair = self
            .test_hooks
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_ref()
            .and_then(|hooks| hooks.async_locked.clone());
        if let Some((entered, release)) = pair {
            let wait_release = release.notified();
            tokio::pin!(wait_release);
            wait_release.as_mut().enable();
            entered.notify_waiters();
            wait_release.await;
        }
    }

    fn clear_evicted_state(&self, id: &'static str, artifact_path: &Path, remove_artifact: bool) {
        let mut states = self.write_states();
        if !matches!(states.get(id), Some(TokenizerState::Evicted)) {
            return;
        }
        states.remove(id);
        if remove_artifact {
            let _ = std::fs::remove_file(artifact_path);
        }
    }

    fn reload_evicted(&self, model: &'static Model) -> Result<Arc<Tokenizer>, DomainError> {
        let id = model.id();
        let _load_guard = self.model_loads[id].acquire_sync();
        {
            let states = self.read_states();
            match states.get(id) {
                Some(TokenizerState::Ready {
                    tokenizer,
                    last_used_tick,
                    last_used_epoch_ms,
                }) => {
                    self.touch_ready(last_used_tick, last_used_epoch_ms);
                    return Ok(Arc::clone(tokenizer));
                }
                Some(TokenizerState::Evicted) => {}
                Some(TokenizerState::Unavailable { error, .. }) => {
                    return Err(DomainError::InternalError(format!(
                        "The tokenizer for '{id}' is unavailable: {error}"
                    )));
                }
                None => {
                    return Err(DomainError::InternalError(format!(
                        "The tokenizer for '{id}' is not prepared"
                    )));
                }
            }
        }
        #[cfg(test)]
        self.fire_sync_locked_hook();
        let source = Self::source(model).ok_or_else(|| {
            DomainError::NotFound(format!("No tokenizer source is known for '{id}'"))
        })?;
        let artifact_path = self.artifact_path(model, source);
        let artifact = match std::fs::read(&artifact_path) {
            Ok(bytes) => bytes,
            Err(error) => {
                // Clear `Evicted` back to uninitialized so subsequent `ensure_model_ready` rebuilds it.
                self.clear_evicted_state(id, &artifact_path, false);
                return Err(DomainError::InternalError(format!(
                    "Failed to reload evicted tokenizer artifact '{}': {error}",
                    artifact_path.display()
                )));
            }
        };
        #[cfg(test)]
        self.load_invocations.fetch_add(1, Ordering::SeqCst);
        let tokenizer = match load(model, artifact) {
            Ok(tokenizer) => tokenizer,
            Err(error) => {
                let remove_corrupt = matches!(error, TokenizerError::Artifact(_));
                self.clear_evicted_state(id, &artifact_path, remove_corrupt);
                return Err(tokenizer_error("reload the compiled tokenizer", id, error));
            }
        };
        self.insert_ready_and_enforce_cap(id, Arc::clone(&tokenizer));
        Ok(tokenizer)
    }

    fn acquire_ready(&self, model: &'static Model) -> Result<Arc<Tokenizer>, DomainError> {
        let id = model.id();
        let evicted = {
            let states = self.read_states();
            match states.get(id) {
                Some(TokenizerState::Ready {
                    tokenizer,
                    last_used_tick,
                    last_used_epoch_ms,
                }) => {
                    self.touch_ready(last_used_tick, last_used_epoch_ms);
                    return Ok(Arc::clone(tokenizer));
                }
                Some(TokenizerState::Evicted) => true,
                Some(TokenizerState::Unavailable { error, .. }) => {
                    return Err(DomainError::InternalError(format!(
                        "The tokenizer for '{id}' is unavailable: {error}"
                    )));
                }
                None => {
                    return Err(DomainError::InternalError(format!(
                        "The tokenizer for '{id}' is not prepared"
                    )));
                }
            }
        };
        if evicted {
            return self.reload_evicted(model);
        }
        unreachable!()
    }

    /// Estimates with the tokenizer for the name: the model's own, or the fallback tokenizer while
    /// the model's source cannot be downloaded.
    fn estimate_with<T>(
        &self,
        name: &str,
        estimate: impl FnOnce(&Tokenizer) -> T,
    ) -> Result<Estimated<T>, DomainError> {
        let model = Self::resolve(name);
        let fallback = {
            let states = self.read_states();
            matches!(
                states.get(model.id()),
                Some(TokenizerState::Unavailable { .. })
            )
        };
        let target_model = if fallback { Self::fallback() } else { model };
        let tokenizer = self.acquire_ready(target_model)?;
        Ok(Estimated {
            value: estimate(&tokenizer),
            fallback,
        })
    }

    /// The model's own tokenizer, which exact methods need.
    fn exact(&self, name: &str) -> Result<Arc<Tokenizer>, DomainError> {
        self.acquire_ready(Self::resolve(name))
    }

    /// Loads the model's artifact, compiling it first when there is none or it does not load.
    async fn prepare(&self, model: &'static Model) -> Result<Arc<Tokenizer>, PrepareError> {
        let id = model.id();
        let source = Self::source(model).ok_or_else(|| {
            DomainError::NotFound(format!("No tokenizer source is known for '{id}'"))
        })?;
        let artifact_path = self.artifact_path(model, source);

        #[cfg(test)]
        self.fire_async_locked_hook().await;
        match tokio::fs::read(&artifact_path).await {
            Ok(artifact) => {
                #[cfg(test)]
                self.load_invocations.fetch_add(1, Ordering::SeqCst);
                match blocking("Tokenizer load", move || load(model, artifact)).await? {
                    Ok(tokenizer) => return Ok(tokenizer),
                    Err(error) => tracing::warn!(
                        model = id,
                        %error,
                        "Rebuilding a tokenizer artifact that does not load"
                    ),
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => {
                return Err(DomainError::InternalError(format!(
                    "Failed to read tokenizer artifact '{}': {error}",
                    artifact_path.display()
                ))
                .into());
            }
        }

        let source_bytes = match source.origin {
            SourceOrigin::Builtin => None,
            SourceOrigin::Bundled(bytes) => Some(
                blocking("Tokenizer source", move || {
                    decompress(bytes, ResourceCompression::Brotli, source.name)
                })
                .await??,
            ),
            SourceOrigin::Remote { file, compression } => {
                Some(self.remote_source(source.name, file, compression).await?)
            }
        };
        let artifact = blocking("Tokenizer compile", move || {
            build_artifact(model, source_bytes)
        })
        .await??;
        self.write_bytes(&artifact_path, &artifact).await?;
        #[cfg(test)]
        self.load_invocations.fetch_add(1, Ordering::SeqCst);
        let tokenizer = blocking("Tokenizer load", move || load(model, artifact))
            .await?
            .map_err(|error| tokenizer_error("load the compiled tokenizer", id, error))?;
        Ok(tokenizer)
    }

    async fn remote_source(
        &self,
        name: &'static str,
        file: PinnedFile,
        compression: ResourceCompression,
    ) -> Result<Vec<u8>, PrepareError> {
        let path = self
            .sources
            .get(file, |_| {})
            .await
            .map_err(|error| match error {
                error @ DomainError::FileIo { .. } => PrepareError::Other(error),
                error => PrepareError::Download(error),
            })?;
        let payload = tokio::fs::read(&path).await.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to read tokenizer source '{}': {error}",
                path.display()
            ))
        })?;
        Ok(blocking("Tokenizer source", move || {
            decompress(&payload, compression, name)
        })
        .await??)
    }

    async fn write_bytes(&self, path: &Path, bytes: &[u8]) -> Result<(), DomainError> {
        if let Some(parent) = path.parent() {
            tokio::fs::create_dir_all(parent).await.map_err(|error| {
                DomainError::InternalError(format!(
                    "Failed to create tokenizer cache directory '{}': {}",
                    parent.display(),
                    error
                ))
            })?;
        }

        let temp_path = Self::temp_cache_path(path);
        tokio::fs::write(&temp_path, bytes).await.map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to persist tokenizer resource to '{}': {}",
                temp_path.display(),
                error
            ))
        })?;

        if let Err(error) = tokio::fs::rename(&temp_path, path).await {
            let _ = tokio::fs::remove_file(&temp_path).await;
            return Err(DomainError::InternalError(format!(
                "Failed to publish tokenizer resource to '{}': {}",
                path.display(),
                error
            )));
        }

        Ok(())
    }

    fn temp_cache_path(path: &Path) -> PathBuf {
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("tokenizer");
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default();
        path.with_file_name(format!(".{file_name}.{}.{}.tmp", std::process::id(), nonce))
    }

    /// Removes what this version does not use from the cache directory: artifacts of another
    /// artifact version or another source, sources no model downloads, and interrupted writes.
    async fn remove_stale_files(&self) -> Result<(), DomainError> {
        let mut used = HashSet::from([self.cache_dir.join(SOURCES_DIR)]);
        let mut downloaded = Vec::new();
        for model in Model::all() {
            let Some(source) = Self::source(model) else {
                continue;
            };
            used.insert(self.artifact_path(model, source));
            if let SourceOrigin::Remote { file, .. } = source.origin {
                downloaded.push(file);
            }
        }
        let cache_dir = self.cache_dir.clone();
        blocking("Tokenizer cache sweep", move || {
            remove_unused(&cache_dir, &used)
        })
        .await?
        .map_err(|error| {
            DomainError::InternalError(format!(
                "Failed to remove stale tokenizer cache files: {error}"
            ))
        })?;
        self.sources.keep_only(&downloaded).await
    }

    /// Forgets `tokenizer`, whose artifact holds a definition MikTik cannot read, and removes the
    /// artifact, so that the next preparation compiles it again. A tokenizer that is no longer the
    /// model's is left alone: the model is prepared again only once it holds no ready tokenizer,
    /// so under the write lock its artifact is still the one `tokenizer` was loaded from.
    fn discard(&self, tokenizer: &Arc<Tokenizer>) {
        let model = tokenizer.model();
        let mut states = self.write_states();
        if !matches!(
            states.get(model.id()),
            Some(TokenizerState::Ready { tokenizer: current, .. }) if Arc::ptr_eq(current, tokenizer)
        ) {
            return;
        }
        states.remove(model.id());
        let Some(source) = Self::source(model) else {
            return;
        };
        let path = self.artifact_path(model, source);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => tracing::warn!(
                path = %path.display(),
                %error,
                "Failed to remove an unusable tokenizer artifact"
            ),
        }
    }

    /// The error of an exact method. An artifact whose definition turns out unusable is
    /// discarded, so that the next call works again.
    fn exact_error(
        &self,
        action: &str,
        tokenizer: &Arc<Tokenizer>,
        error: TokenizerError,
    ) -> DomainError {
        if matches!(error, TokenizerError::Artifact(_)) {
            self.discard(tokenizer);
        }
        tokenizer_error(action, tokenizer.model().id(), error)
    }
}

#[async_trait::async_trait]
impl TokenizerRepository for MiktikTokenizerRepository {
    async fn ensure_model_ready(&self, name: &str) -> Result<(), DomainError> {
        self.capture_runtime_handle();
        let model = Self::resolve(name);
        if self.is_settled(model) {
            return Ok(());
        }

        self.swept
            .get_or_init(|| async {
                if let Err(error) = self.remove_stale_files().await {
                    tracing::warn!(%error, "Tokenizer cache keeps stale files");
                }
            })
            .await;
        let _load_guard = self.model_loads[model.id()].acquire_async().await;
        if self.is_settled(model) {
            return Ok(());
        }

        match self.prepare(model).await {
            Ok(tokenizer) => {
                self.insert_ready_and_enforce_cap(model.id(), tokenizer);
                Ok(())
            }
            Err(PrepareError::Download(error)) => {
                tracing::warn!(
                    model = model.id(),
                    %error,
                    "Estimating with the fallback tokenizer until the tokenizer source downloads"
                );
                self.write_states().insert(
                    model.id(),
                    TokenizerState::Unavailable {
                        error: error.to_string(),
                        retry_at: Instant::now() + DOWNLOAD_RETRY_AFTER,
                    },
                );
                self.ensure_model_ready(FALLBACK_TOKENIZER).await
            }
            Err(PrepareError::Other(error)) => Err(error),
        }
    }

    fn encode(&self, model: &str, text: &str) -> Result<Vec<u32>, DomainError> {
        let tokenizer = self.exact(model)?;
        tokenizer
            .encode(text)
            .map_err(|error| self.exact_error("encode text", &tokenizer, error))
    }

    fn decode(&self, model: &str, token_ids: &[u32]) -> Result<String, DomainError> {
        let tokenizer = self.exact(model)?;
        tokenizer
            .decode(token_ids)
            .map_err(|error| self.exact_error("decode token ids", &tokenizer, error))
    }

    fn decode_chunks(&self, model: &str, token_ids: &[u32]) -> Result<Vec<String>, DomainError> {
        let tokenizer = self.exact(model)?;
        Ok(token_ids
            .iter()
            .map(|id| {
                tokenizer
                    .decode(&[*id])
                    .unwrap_or_else(|_| "\u{fffd}".to_string())
            })
            .collect())
    }

    fn estimate_messages(
        &self,
        model: &str,
        requests: &[&[Value]],
    ) -> Result<Estimated<Vec<usize>>, DomainError> {
        self.estimate_with(model, |tokenizer| {
            let estimate = |text: &str| tokenizer.estimate_tokens(text);
            match MessageFraming::of(tokenizer.model()) {
                Some(framing) => requests
                    .iter()
                    .map(|messages| framing.total(messages, estimate))
                    .collect(),
                None => {
                    let mut text = String::new();
                    requests
                        .iter()
                        .map(|messages| estimate(message_values_text(messages, &mut text)))
                        .collect()
                }
            }
        })
    }

    fn estimate_text(&self, model: &str, text: &str) -> Result<Estimated<usize>, DomainError> {
        self.estimate_with(model, |tokenizer| tokenizer.estimate_tokens(text))
    }

    fn estimate_text_prefixes(
        &self,
        model: &str,
        base: &str,
        suffixes: &[String],
        stop_at: Option<usize>,
    ) -> Result<Estimated<Vec<usize>>, DomainError> {
        self.estimate_with(model, |tokenizer| {
            let framing_tokens = MessageFraming::of(tokenizer.model())
                .map_or(0, |framing| framing.content_message());

            // Empty text has no message around it, as the frontend counts it.
            let empty_prefixes = if base.is_empty() {
                suffixes
                    .iter()
                    .take_while(|suffix| suffix.is_empty())
                    .count()
            } else {
                0
            };
            let mut estimates = vec![0; empty_prefixes];
            if empty_prefixes == suffixes.len() || (empty_prefixes > 0 && stop_at == Some(0)) {
                estimates.resize(suffixes.len(), 0);
                return estimates;
            }

            let content_stop_at = stop_at.map(|limit| limit.saturating_sub(framing_tokens));
            estimates.extend(
                tokenizer
                    .estimate_cumulative_token_counts(
                        base,
                        &suffixes[empty_prefixes..],
                        content_stop_at,
                    )
                    .into_iter()
                    .map(|estimate| estimate + framing_tokens),
            );
            estimates
        })
    }
}

/// SillyTavern's count of OpenAI-style message JSON, for models whose provider frames each
/// message: every message adds the model's framing and the tokens of each of its values, a `name`
/// key adjusts that, and the reply adds SillyTavern's tokens.
struct MessageFraming {
    per_message: usize,
    per_name: isize,
    per_reply: usize,
}

impl MessageFraming {
    /// `None` when only message content counts.
    fn of(model: &Model) -> Option<Self> {
        let Framing::ChatMl { per_message, .. } = model.framing() else {
            return None;
        };
        // This snapshot counts a name in place of the role, and since 2023-10 adds up to nine
        // tokens to every request.
        let legacy = model.id() == "gpt-3.5-turbo-0301";
        Some(Self {
            per_message,
            per_name: if legacy { -1 } else { 1 },
            per_reply: SILLYTAVERN_REPLY_TOKENS + if legacy { 9 } else { 0 },
        })
    }

    fn total(&self, messages: &[Value], estimate: impl Fn(&str) -> usize) -> usize {
        let mut total = self.per_reply;
        for message in messages {
            total += self.per_message;
            match message {
                Value::Object(map) => {
                    for (key, value) in map {
                        total += estimate(&value_text(value));
                        if key == "name" {
                            total = total.saturating_add_signed(self.per_name);
                        }
                    }
                }
                _ => total += estimate(&value_text(message)),
            }
        }
        total
    }

    /// The tokens a message of only content adds to its content.
    fn content_message(&self) -> usize {
        self.per_message + self.per_reply
    }
}

fn value_text(value: &Value) -> Cow<'_, str> {
    match value {
        Value::String(text) => Cow::Borrowed(text),
        _ => Cow::Owned(value.to_string()),
    }
}

/// The values of every message, as one text written into `text`.
fn message_values_text<'a>(messages: &[Value], text: &'a mut String) -> &'a str {
    text.clear();
    let mut first = true;
    let mut push = |value: &Value| {
        if !std::mem::take(&mut first) {
            text.push_str("\n\n");
        }
        text.push_str(&value_text(value));
    };
    for message in messages {
        match message {
            Value::Object(map) => map.values().for_each(&mut push),
            _ => push(message),
        }
    }
    text
}

/// The artifact of `model`'s tokenizer, from `source` or, for a built-in encoding, from MikTik.
fn build_artifact(model: &'static Model, source: Option<Vec<u8>>) -> Result<Vec<u8>, DomainError> {
    let registry = TokenizerRegistry::new();
    if let Some(source) = source {
        registry
            .register_model_bytes(model.id(), source)
            .map_err(|error| tokenizer_error("register the tokenizer source", model.id(), error))?;
    }
    registry
        .get(model.id())
        .map(|tokenizer| tokenizer.to_bytes())
        .map_err(|error| tokenizer_error("convert the tokenizer source", model.id(), error))
}

fn load(model: &'static Model, artifact: Vec<u8>) -> Result<Arc<Tokenizer>, TokenizerError> {
    let registry = TokenizerRegistry::with_segment_cache(SEGMENT_CACHE_BYTES);
    registry.register_model_bytes(model.id(), artifact)?;
    registry.get(model.id())
}

fn decompress(
    payload: &[u8],
    compression: ResourceCompression,
    source_name: &str,
) -> Result<Vec<u8>, DomainError> {
    let mut decoder: Box<dyn Read + '_> = match compression {
        ResourceCompression::None => return Ok(payload.to_vec()),
        ResourceCompression::Gzip => Box::new(GzDecoder::new(Cursor::new(payload))),
        ResourceCompression::Brotli => Box::new(Decompressor::new(payload, BROTLI_BUFFER_BYTES)),
    };
    let mut decompressed = Vec::new();
    decoder.read_to_end(&mut decompressed).map_err(|error| {
        DomainError::InternalError(format!(
            "Failed to decompress tokenizer payload '{}': {}",
            source_name, error
        ))
    })?;
    Ok(decompressed)
}

/// Removes every entry under `dir` that is not in `used` or on the way to it.
fn remove_unused(dir: &Path, used: &HashSet<PathBuf>) -> io::Result<()> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        if used.contains(&path) {
            continue;
        }
        if used.iter().any(|used_path| used_path.starts_with(&path)) {
            remove_unused(&path, used)?;
        } else if entry.file_type()?.is_dir() {
            std::fs::remove_dir_all(&path)?;
        } else {
            std::fs::remove_file(&path)?;
        }
    }
    Ok(())
}

/// Runs CPU-bound work off the async runtime.
async fn blocking<T: Send + 'static>(
    task: &'static str,
    work: impl FnOnce() -> T + Send + 'static,
) -> Result<T, DomainError> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|error| DomainError::InternalError(format!("{task} task failed: {error}")))
}

fn tokenizer_error(action: &str, model: &str, error: TokenizerError) -> DomainError {
    DomainError::InternalError(format!("Failed to {action} for '{model}': {error}"))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use miktik::Model;
    use serde_json::json;

    use super::MiktikTokenizerRepository;
    use tt_adapter_http::HttpClientPool;
    use tt_ports::repositories::tokenizer_repository::TokenizerRepository;

    const TEST_USER_AGENT: &str = "TauriTavern/test";

    fn repository(cache_dir: &std::path::Path) -> MiktikTokenizerRepository {
        MiktikTokenizerRepository::new(
            cache_dir.to_path_buf(),
            Arc::new(HttpClientPool::new(TEST_USER_AGENT)),
        )
    }

    async fn prepared(cache_dir: &std::path::Path, models: &[&str]) -> MiktikTokenizerRepository {
        let repository = repository(cache_dir);
        for model in models {
            repository
                .ensure_model_ready(model)
                .await
                .expect("tokenizer should prepare");
        }
        repository
    }

    #[test]
    fn every_miktik_model_has_a_source() {
        for model in Model::all() {
            assert!(
                MiktikTokenizerRepository::source(model).is_some(),
                "no tokenizer source for '{}'",
                model.id()
            );
        }
    }

    #[tokio::test]
    async fn bundled_models_and_unknown_names_estimate_without_network() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let names = [
            "claude-3-7-sonnet",
            "deepseek-chat",
            "gemini-2.0-flash",
            "kimi-k3",
            "qwen-plus",
            "qwen3.6-plus",
            "glm-5.3",
            "my-local-model",
            "gpt-4o",
        ];
        let repository = prepared(temp.path(), &names).await;
        let messages = [json!({"role": "user", "content": "hello world, 世界"})];

        let estimates = names.map(|name| {
            repository
                .estimate_messages(name, &[&messages])
                .expect("prepared tokenizer should estimate")
        });

        assert!(estimates.iter().all(|estimate| estimate.value[0] > 0));
        assert_eq!(estimates[7], estimates[8], "unknown names use o200k");
        assert!(
            estimates.iter().all(|estimate| !estimate.fallback),
            "o200k is the tokenizer of unknown names, not a fallback"
        );
    }

    #[tokio::test]
    async fn local_engines_match_golden_text() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let text = "Hello, 世界 👨‍👩‍👧‍👦\n";
        let cases: [(&str, &[u32]); 3] = [
            (
                "gpt2",
                &[
                    15496, 11, 220, 10310, 244, 45911, 234, 50169, 101, 447, 235, 41840, 102, 447,
                    235, 41840, 100, 447, 235, 41840, 99, 198,
                ],
            ),
            (
                "claude",
                &[
                    10002, 16, 225, 1499, 249, 37413, 41270, 244, 106, 477, 240, 53965, 107, 477,
                    240, 53965, 105, 477, 240, 53965, 104, 203,
                ],
            ),
            // Gemma 3, as the reference SentencePiece encodes it.
            (
                "gemma",
                &[
                    9259, 236764, 84679, 236743, 243874, 237243, 243767, 237243, 244814, 237243,
                    244990, 107,
                ],
            ),
        ];
        let repository = prepared(temp.path(), &cases.map(|(model, _)| model)).await;

        for (model, expected_ids) in cases {
            let ids = repository
                .encode(model, text)
                .expect("golden text should encode");
            assert_eq!(ids, expected_ids, "token ids changed for '{model}'");
            assert_eq!(
                repository
                    .decode(model, &ids)
                    .expect("golden token ids should decode"),
                text,
                "roundtrip changed for '{model}'"
            );
        }
    }

    #[tokio::test]
    async fn tokenizers_load_from_artifacts_and_the_cache_keeps_only_what_is_used() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let text = "Artifacts load in milliseconds.\n世界设定 🙂\n";
        let models = ["gpt-4o", "claude"];
        let compiled = prepared(temp.path(), &models).await;
        let estimates = models.map(|model| compiled.estimate_text(model, text).unwrap().value);
        let ids = models.map(|model| compiled.encode(model, text).unwrap());

        let artifact_dir = temp
            .path()
            .join("compiled")
            .join(format!("v{}", miktik::ARTIFACT_VERSION));
        let claude_artifact = artifact_dir.join("claude-claude.json.mtk");
        let stale = [
            temp.path()
                .join("compiled")
                .join("v0")
                .join("claude-claude.json.mtk"),
            artifact_dir.join("gemma-gemma.model.mtk"),
            temp.path().join("gemma.model"),
            temp.path().join("kimi.tiktoken"),
            temp.path().join(".claude.json.1.2.tmp"),
        ];
        for path in &stale {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, b"stale").unwrap();
        }
        std::fs::write(&claude_artifact, b"not an artifact").unwrap();

        let loaded = prepared(temp.path(), &models).await;
        let reloaded_estimates =
            models.map(|model| loaded.estimate_text(model, text).unwrap().value);
        let reloaded_ids = models.map(|model| loaded.encode(model, text).unwrap());
        let rebuilt = std::fs::read(&claude_artifact).unwrap();
        let mut kept = std::fs::read_dir(&artifact_dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect::<Vec<_>>();
        kept.sort();
        let stale_left = stale.iter().filter(|path| path.exists()).count();

        assert_eq!(reloaded_estimates, estimates);
        assert_eq!(reloaded_ids, ids);
        assert!(
            rebuilt.starts_with(b"MIKTIK"),
            "the damaged artifact is rebuilt"
        );
        assert_eq!(kept, ["claude-claude.json.mtk", "gpt-4o-o200k_base.mtk"]);
        assert_eq!(stale_left, 0);
    }

    #[tokio::test]
    async fn sources_that_cannot_download_estimate_with_the_fallback_until_they_do() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let http_clients = Arc::new(HttpClientPool::new(TEST_USER_AGENT));
        http_clients.block_requests_for_invalid_proxy();
        let repository = MiktikTokenizerRepository::new(temp.path().to_path_buf(), http_clients);
        let text = "A source that cannot download.\n下载不了的源。";

        repository
            .ensure_model_ready("llama3")
            .await
            .expect("an undownloadable source should not fail estimates");
        let estimate = repository.estimate_text("llama3", text).unwrap();
        let fallback = repository.estimate_text("gpt-4o", text).unwrap();
        let exact = repository.encode("llama3", text);

        assert_eq!(estimate.value, fallback.value);
        assert!(
            estimate.fallback,
            "an estimate of the fallback tokenizer says so"
        );
        assert!(!fallback.fallback);
        assert!(
            exact.is_err(),
            "exact methods need the model's own tokenizer"
        );
    }

    #[tokio::test]
    async fn a_late_error_of_a_replaced_tokenizer_keeps_its_replacement() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repository = prepared(temp.path(), &["claude"]).await;
        let artifact = temp
            .path()
            .join("compiled")
            .join(format!("v{}", miktik::ARTIFACT_VERSION))
            .join("claude-claude.json.mtk");

        let replaced = repository.exact("claude").unwrap();
        repository.discard(&replaced);
        repository.ensure_model_ready("claude").await.unwrap();
        let replacement = repository.exact("claude").unwrap();
        repository.discard(&replaced);
        let current = repository.exact("claude");
        let artifact_kept = artifact.exists();

        assert!(Arc::ptr_eq(&current.unwrap(), &replacement));
        assert!(artifact_kept);
    }

    #[tokio::test]
    async fn openai_0301_keeps_legacy_message_count_rules() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let repository = prepared(temp.path(), &["gpt-3.5-turbo-0301", "gpt-4"]).await;
        let messages = [json!({"role": "user", "name": "Alice", "content": "hello"})];

        let legacy = repository
            .estimate_messages("gpt-3.5-turbo-0301", &[&messages])
            .unwrap()
            .value[0];
        let modern = repository
            .estimate_messages("gpt-4", &[&messages])
            .unwrap()
            .value[0];

        assert_eq!(legacy, modern + 8);
    }

    #[tokio::test]
    async fn prefix_estimates_equal_the_estimate_of_each_prefix() {
        let temp = tempfile::tempdir().expect("create temp dir");
        let models = [
            "gpt-4o",
            "gpt-3.5-turbo-0301",
            "claude",
            "deepseek",
            "gemma",
        ];
        let repository = prepared(temp.path(), &models).await;
        let fragments = [
            "",
            "a",
            "bc",
            "  ",
            "\n",
            " \n ",
            "punctuation!?",
            "世界",
            "设定。",
            "\u{1f642}",
            "e\u{301}",
            "<|not-a-special-token|>",
        ];

        for model in models {
            for base_index in 0..fragments.len() {
                let base = fragments[..base_index].concat();
                let suffixes = (0..32)
                    .map(|index| fragments[(base_index + index) % fragments.len()].to_string())
                    .collect::<Vec<_>>();

                let mut content = base.clone();
                let expected = suffixes
                    .iter()
                    .map(|suffix| {
                        content.push_str(suffix);
                        if content.is_empty() {
                            return 0;
                        }
                        repository
                            .estimate_messages(model, &[&[json!({ "content": content })]])
                            .unwrap()
                            .value[0]
                    })
                    .collect::<Vec<_>>();
                let actual = repository
                    .estimate_text_prefixes(model, &base, &suffixes, None)
                    .unwrap()
                    .value;
                assert_eq!(actual, expected, "prefix estimates changed for {model}");

                let stop_at = expected[20];
                let stop_index = expected.iter().position(|&count| count >= stop_at).unwrap();
                let mut stopped = expected.clone();
                stopped[stop_index..].fill(expected[stop_index]);
                assert_eq!(
                    repository
                        .estimate_text_prefixes(model, &base, &suffixes, Some(stop_at))
                        .unwrap()
                        .value,
                    stopped,
                    "prefix estimates did not stop for {model}"
                );
            }
        }
    }

    #[tokio::test]
    async fn resident_tokenizers_are_capped_and_reload_from_artifact_on_eviction() {
        let temp = tempfile::tempdir().expect("temp dir");
        let repository = prepared(temp.path(), &["gpt-4o", "claude", "deepseek"]).await;

        let ready_count = repository
            .read_states()
            .values()
            .filter(|state| matches!(state, super::TokenizerState::Ready { .. }))
            .count();
        assert_eq!(ready_count, super::MAX_RESIDENT_TOKENIZERS);

        // Even the evicted model transparently reloads from its persisted .mtk artifact.
        let count = repository
            .estimate_text("gpt-4o", "hello world")
            .expect("evicted tokenizer should reload transparently");
        assert!(count.value > 0);
        let chunks = repository
            .decode_chunks("gpt-4o", &repository.encode("gpt-4o", "hello").unwrap())
            .expect("batch chunk decode");
        assert!(!chunks.is_empty());
    }

    #[tokio::test]
    async fn lru_evicts_least_recently_used_model_after_hit() {
        let temp = tempfile::tempdir().expect("temp dir");
        // Prepare A ("gpt-4o") then B ("claude"), then hit A so B becomes least recently used.
        let repository = prepared(temp.path(), &["gpt-4o", "claude"]).await;
        let _ = repository
            .estimate_text("gpt-4o", "touch model A to refresh LRU")
            .expect("hit model A");

        // Preparing C ("deepseek") under MAX_RESIDENT_TOKENIZERS=2 must evict B, keeping A and C resident.
        repository
            .ensure_model_ready("deepseek")
            .await
            .expect("prepare model C");

        let states = repository.read_states();
        assert!(matches!(
            states.get("gpt-4o"),
            Some(super::TokenizerState::Ready { .. })
        ));
        assert!(matches!(
            states.get("deepseek"),
            Some(super::TokenizerState::Ready { .. })
        ));
        assert!(matches!(
            states.get("claude"),
            Some(super::TokenizerState::Evicted)
        ));
    }

    #[tokio::test]
    async fn idle_ttl_unloads_resident_tokenizers_and_concurrent_reload_succeeds() {
        use std::time::Duration;
        let temp = tempfile::tempdir().expect("temp dir");
        let repository = Arc::new(MiktikTokenizerRepository::with_idle_unload(
            temp.path().to_path_buf(),
            Arc::new(HttpClientPool::new("test")),
            Duration::from_millis(40),
        ));
        repository.ensure_model_ready("gpt-4o").await.unwrap();
        repository.ensure_model_ready("claude").await.unwrap();
        let baseline_count = repository
            .estimate_text("gpt-4o", "concurrent reload check")
            .unwrap()
            .value;

        // Wait deterministically via notification for idle TTL sweep to demote all resident models.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let ready_count = repository
                .read_states()
                .values()
                .filter(|state| matches!(state, super::TokenizerState::Ready { .. }))
                .count();
            if ready_count == 0 {
                break;
            }
            let notified = repository.idle_evicted_notify.notified();
            tokio::time::timeout_at(deadline, notified)
                .await
                .expect("idle sweep must evict resident tokenizers before timeout");
        }

        // Concurrent reloads from plain OS threads (no Tokio runtime handle) must succeed
        // AND still reschedule the idle unload timer on the owning runtime.
        let workers = 6;
        let barrier = Arc::new(std::sync::Barrier::new(workers));
        let mut handles = Vec::with_capacity(workers);
        for _ in 0..workers {
            let repo = Arc::clone(&repository);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                assert!(
                    tokio::runtime::Handle::try_current().is_err(),
                    "worker must run on a plain OS thread without a current Tokio handle"
                );
                barrier.wait();
                repo.estimate_text("gpt-4o", "concurrent reload check")
                    .expect("concurrent reload succeeds")
                    .value
            }));
        }
        for handle in handles {
            assert_eq!(handle.join().expect("worker joined"), baseline_count);
        }

        // Verify the reloaded tokenizer is automatically evicted again by the idle TTL timer.
        let second_deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        loop {
            let ready_count = repository
                .read_states()
                .values()
                .filter(|state| matches!(state, super::TokenizerState::Ready { .. }))
                .count();
            if ready_count == 0 {
                break;
            }
            let notified = repository.idle_evicted_notify.notified();
            tokio::time::timeout_at(second_deadline, notified)
                .await
                .expect("plain-thread reload must re-arm idle sweep and evict again");
        }
    }

    #[tokio::test]
    async fn evicted_tokenizer_recovers_after_artifact_deleted_or_corrupted() {
        let temp = tempfile::tempdir().expect("temp dir");
        let repository = prepared(temp.path(), &["gpt-4o", "claude", "deepseek"]).await;
        // gpt-4o was evicted under MAX_RESIDENT_TOKENIZERS = 2.
        assert!(matches!(
            repository.read_states().get("gpt-4o"),
            Some(super::TokenizerState::Evicted)
        ));

        let gpt_model = MiktikTokenizerRepository::resolve("gpt-4o");
        let gpt_source = MiktikTokenizerRepository::source(gpt_model).expect("gpt-4o source");
        let gpt_artifact = repository.artifact_path(gpt_model, gpt_source);
        assert!(gpt_artifact.exists());

        // 1. Delete evicted .mtk: direct sync encode fails with a clear error and clears stuck Evicted state;
        //    ensure_model_ready then rebuilds the artifact and restores encoding.
        std::fs::remove_file(&gpt_artifact).expect("delete evicted gpt-4o artifact");
        assert!(repository.encode("gpt-4o", "hello").is_err());
        assert!(
            repository.read_states().get("gpt-4o").is_none(),
            "failed evicted reload must clear Evicted state so preparation can rebuild"
        );
        repository
            .ensure_model_ready("gpt-4o")
            .await
            .expect("ensure_model_ready rebuilds deleted artifact");
        assert!(gpt_artifact.exists());
        assert!(!repository.encode("gpt-4o", "hello").unwrap().is_empty());

        // 2. Now claude was evicted when gpt-4o re-entered: corrupt claude's .mtk on disk and call
        //    ensure_model_ready directly without hitting sync reload first.
        assert!(matches!(
            repository.read_states().get("claude"),
            Some(super::TokenizerState::Evicted)
        ));
        let claude_model = MiktikTokenizerRepository::resolve("claude");
        let claude_source = MiktikTokenizerRepository::source(claude_model).expect("claude source");
        let claude_artifact = repository.artifact_path(claude_model, claude_source);
        std::fs::write(&claude_artifact, b"corrupted-mtk-bytes")
            .expect("corrupt evicted claude artifact");

        repository
            .ensure_model_ready("claude")
            .await
            .expect("ensure_model_ready rebuilds corrupted evicted artifact");
        let tokens = repository
            .encode("claude", "corrupt artifact recovery")
            .expect("encoding succeeds after corrupt artifact rebuild");
        assert!(!tokens.is_empty());
    }

    #[tokio::test]
    async fn sync_reload_and_async_prepare_coordinate_same_model_without_duplicate_load_or_stale_delete()
     {
        use std::sync::atomic::Ordering;

        let temp = tempfile::tempdir().expect("temp dir");
        let repository = Arc::new(prepared(temp.path(), &["gpt-4o", "claude", "deepseek"]).await);
        let gpt_model = MiktikTokenizerRepository::resolve("gpt-4o");
        let gpt_source = MiktikTokenizerRepository::source(gpt_model).expect("gpt-4o source");
        let gpt_artifact = repository.artifact_path(gpt_model, gpt_source);
        assert!(matches!(
            repository.read_states().get("gpt-4o"),
            Some(super::TokenizerState::Evicted)
        ));

        // 1. Normal concurrent single-flight: sync reload holds shared coordinator while async
        //    ensure_model_ready parks on it -> vocabulary loads strictly ONCE.
        let sync_entered = Arc::new(std::sync::Barrier::new(2));
        let sync_release = Arc::new(std::sync::Barrier::new(2));
        *repository.test_hooks.lock().unwrap() = Some(super::TestInterleaveHooks {
            async_locked: None,
            sync_locked: Some((Arc::clone(&sync_entered), Arc::clone(&sync_release))),
        });
        let loads_before = repository.load_invocations.load(Ordering::SeqCst);

        let repo_sync = Arc::clone(&repository);
        let sync_handle = std::thread::spawn(move || repo_sync.encode("gpt-4o", "single-flight"));
        sync_entered.wait();

        let async_parked = repository.model_loads["gpt-4o"].waiter_parked.notified();
        tokio::pin!(async_parked);
        async_parked.as_mut().enable();
        let repo_async = Arc::clone(&repository);
        let async_handle =
            tokio::spawn(async move { repo_async.ensure_model_ready("gpt-4o").await });
        async_parked.await;

        sync_release.wait();
        let sync_tokens = sync_handle
            .join()
            .expect("sync thread joined")
            .expect("sync encode succeeds");
        async_handle
            .await
            .expect("async task joined")
            .expect("async ensure_model_ready sees Ready without reloading");
        assert!(!sync_tokens.is_empty());
        assert_eq!(
            repository.load_invocations.load(Ordering::SeqCst) - loads_before,
            1,
            "concurrent sync reload and async prepare for the same model must load once"
        );
        *repository.test_hooks.lock().unwrap() = None;

        // 2. Corrupt-artifact interleaving A (async prepare holds shared coordinator while sync reload waits):
        //    async rebuilds & publishes fresh .mtk; waiting sync reload sees Ready, succeeds, and never deletes fresh .mtk.
        repository.ensure_model_ready("claude").await.unwrap();
        repository.ensure_model_ready("deepseek").await.unwrap();
        assert!(matches!(
            repository.read_states().get("gpt-4o"),
            Some(super::TokenizerState::Evicted)
        ));
        std::fs::write(&gpt_artifact, b"corrupt-interleave-a").expect("corrupt artifact A");

        let async_entered = Arc::new(tokio::sync::Notify::new());
        let async_release = Arc::new(tokio::sync::Notify::new());
        let wait_async_entered = async_entered.notified();
        tokio::pin!(wait_async_entered);
        wait_async_entered.as_mut().enable();
        *repository.test_hooks.lock().unwrap() = Some(super::TestInterleaveHooks {
            async_locked: Some((Arc::clone(&async_entered), Arc::clone(&async_release))),
            sync_locked: None,
        });

        let repo_async = Arc::clone(&repository);
        let async_rebuild =
            tokio::spawn(async move { repo_async.ensure_model_ready("gpt-4o").await });
        wait_async_entered.await;

        let sync_parked = repository.model_loads["gpt-4o"].waiter_parked.notified();
        tokio::pin!(sync_parked);
        sync_parked.as_mut().enable();
        let repo_sync = Arc::clone(&repository);
        let sync_waiting =
            std::thread::spawn(move || repo_sync.encode("gpt-4o", "after async rebuild"));
        sync_parked.await;

        async_release.notify_waiters();
        async_rebuild
            .await
            .expect("async rebuild joined")
            .expect("async rebuild succeeds");
        let recovered_a = sync_waiting
            .join()
            .expect("sync thread joined")
            .expect("sync encode sees Ready");
        assert_eq!(
            recovered_a,
            repository.encode("gpt-4o", "after async rebuild").unwrap()
        );
        assert!(
            gpt_artifact.exists(),
            "freshly published artifact must remain intact on disk"
        );
        *repository.test_hooks.lock().unwrap() = None;

        // 3. Corrupt-artifact interleaving B (sync reload holds shared coordinator on corrupt file while async waits):
        //    sync reads corrupt bytes, deletes corrupt .mtk, clears Evicted and returns error;
        //    waiting async prepare then runs, rebuilds & publishes fresh .mtk, leaving valid file and Ready state.
        repository.ensure_model_ready("claude").await.unwrap();
        repository.ensure_model_ready("deepseek").await.unwrap();
        assert!(matches!(
            repository.read_states().get("gpt-4o"),
            Some(super::TokenizerState::Evicted)
        ));
        std::fs::write(&gpt_artifact, b"corrupt-interleave-b").expect("corrupt artifact B");

        let sync_entered = Arc::new(std::sync::Barrier::new(2));
        let sync_release = Arc::new(std::sync::Barrier::new(2));
        *repository.test_hooks.lock().unwrap() = Some(super::TestInterleaveHooks {
            async_locked: None,
            sync_locked: Some((Arc::clone(&sync_entered), Arc::clone(&sync_release))),
        });

        let repo_sync = Arc::clone(&repository);
        let sync_corrupt = std::thread::spawn(move || repo_sync.encode("gpt-4o", "hits corrupt"));
        sync_entered.wait();

        let async_parked = repository.model_loads["gpt-4o"].waiter_parked.notified();
        tokio::pin!(async_parked);
        async_parked.as_mut().enable();
        let repo_async = Arc::clone(&repository);
        let async_waiting =
            tokio::spawn(async move { repo_async.ensure_model_ready("gpt-4o").await });
        async_parked.await;

        sync_release.wait();
        assert!(
            sync_corrupt.join().expect("sync thread joined").is_err(),
            "sync reload on corrupt artifact returns explicit error"
        );
        async_waiting
            .await
            .expect("async task joined")
            .expect("waiting async prepare rebuilds fresh artifact");
        assert!(
            gpt_artifact.exists(),
            "rebuilt artifact must not be deleted by prior sync error"
        );
        let recovered_b = repository
            .encode("gpt-4o", "after sync-first interleave")
            .expect("encode succeeds");
        assert!(!recovered_b.is_empty());
        *repository.test_hooks.lock().unwrap() = None;
    }
}
