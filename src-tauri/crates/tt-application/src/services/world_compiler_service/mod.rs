//! Application service layer for the World Compiler (Plan A) architecture.
//!
//! Coordinates compile-on-write incremental IR construction (`offline_compiler`),
//! provider-agnostic LLM calls via Tavern's `ChatCompletionService` (`llm_client`),
//! and per-turn External World Environment retrieval, Planned Reconstruction,
//! and 1-hop RLM atomic verbatim closure (`planner`).

mod background_llm_governance;
pub mod llm_client;
pub mod offline_compiler;
pub mod planner;

#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tracing::warn;

use crate::errors::ApplicationError;
use crate::services::embedding_service::{EmbeddingService, EmbeddingSourceContext, VectorSource};
use background_llm_governance::{
    BackgroundEntryGate, BackgroundEntryKey, BackgroundLlmGovernanceState,
    header_governance_fingerprint,
};
use tokio_util::sync::CancellationToken;
use tt_domain::errors::DomainError;
use tt_domain::models::settings::{
    WorldCompilerApi, WorldCompilerEmbeddingSource, WorldCompilerSettings,
};
use tt_domain::models::world_info::compiler::{
    CompiledBookManifest, CompiledEntryRecord, CompiledUnit, CompilerSourceMode, EntryAudience,
    EntrySemanticRole,
};
use tt_ports::repositories::settings_repository::SettingsRepository;
use tt_ports::repositories::vector_repository::{LocalEmbeddingModel, VectorRepository};
use tt_ports::repositories::world_compiler_repository::WorldCompilerRepository;
use tt_ports::repositories::world_info_repository::{WorldEntryHeader, WorldInfoRepository};

const BACKGROUND_LLM_UPGRADE_TOKEN_THRESHOLD: usize = 220;

pub use background_llm_governance::{
    BackgroundLlmGovernanceConfig, BackgroundLlmGovernanceSnapshot,
};
pub use llm_client::{
    ChatCompletionCompilerLlmClient, CompilerLlmCacheUsageSnapshot, CompilerLlmRequest,
    CompilerLlmResponse, ResolvedManualLlmRoute, WorldCompilerLlmClient,
    resolve_manual_compiler_llm_route, sanitize_error_for_log, sanitize_text_for_log,
};
pub use offline_compiler::{CompileBooksOptions, CompileBooksReport};
pub use planner::{
    BriefTokenCount, PendingTurnMemoryCommit, PlannedWorldContextRequest,
    PlannedWorldContextResult, TurnMemoryDiagnosticsSnapshot, TurnSessionContext,
    WorldCompilerTurnTrace, WorldEntryRuntimeEvaluator,
};

/// Per-book read-only World Compiler IR & unit-vector status DTO for UI inspection.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldCompilerBookStatus {
    pub book_name: String,
    pub total_entries: usize,
    pub enabled_entries: usize,
    pub llm_compiled_entries: usize,
    pub local_compiled_entries: usize,
    pub uncompiled_entries: usize,
    pub compiled_units: usize,
    pub vector_eligible_units: usize,
    pub vectorized_units: usize,
    pub book_role: String,
    pub last_compiled_at_ms: i64,
}

/// Safe numeric-only summary of automatic background offline LLM governance state.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldCompilerGovernanceStatus {
    pub total_llm_calls: usize,
    pub total_succeeded_entries: usize,
    pub total_failed_entries: usize,
    pub total_deferred_budget_entries: usize,
    pub window_calls_used: usize,
    pub window_calls_limit: usize,
    pub window_tokens_used: usize,
    pub window_tokens_limit: usize,
    pub active_quarantined_entries: usize,
}

/// Read-safe World Compiler status snapshot (never exposes secrets or raw API endpoints).
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorldCompilerStatusSnapshot {
    pub mode: String,
    pub embedding_source: String,
    pub embedding_model: Option<String>,
    pub remote_api_configured: bool,
    pub llm_route_source: String,
    pub llm_route_label: Option<String>,
    pub offline_llm_compile_enabled: bool,
    pub auto_vector_index_enabled: bool,
    pub background_governance: WorldCompilerGovernanceStatus,
    pub books: Vec<WorldCompilerBookStatus>,
}

/// Parses a configured local embedding model ID, falling back to `LocalEmbeddingModel::default()`.
pub fn parse_world_compiler_local_embedding_model(raw: &str) -> LocalEmbeddingModel {
    LocalEmbeddingModel::from_id(raw.trim()).unwrap_or_default()
}

/// Returns `true` when `api` contains non-empty `base_url`, `model`, and `secret_id`.
pub fn is_remote_compiler_api_configured(api: Option<&WorldCompilerApi>) -> bool {
    api.is_some_and(|a| {
        !a.base_url.trim().is_empty()
            && !a.model.trim().is_empty()
            && !a.secret_id.trim().is_empty()
    })
}

const MAX_QUERY_EMBED_CACHE_ENTRIES: usize = 128;
const QUERY_EMBED_CACHE_TTL: std::time::Duration = std::time::Duration::from_secs(300);

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct QueryEmbeddingCacheKey {
    profile: String,
    query_sha256: [u8; 32],
}

#[derive(Debug)]
struct QueryEmbeddingCacheEntry {
    last_used: u64,
    inserted_at: std::time::Instant,
    vec: Vec<f32>,
}

#[derive(Debug, Default)]
struct QueryEmbeddingCache {
    entries: HashMap<QueryEmbeddingCacheKey, QueryEmbeddingCacheEntry>,
    generation: u64,
    next_access: u64,
    hits: u64,
    misses: u64,
}

impl QueryEmbeddingCache {
    fn key(profile: &str, text: &str) -> QueryEmbeddingCacheKey {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(text.as_bytes());
        let digest: [u8; 32] = hasher.finalize().into();
        QueryEmbeddingCacheKey {
            profile: profile.to_string(),
            query_sha256: digest,
        }
    }

    fn get(&mut self, profile: &str, text: &str) -> Option<Vec<f32>> {
        let key = Self::key(profile, text);
        let now = std::time::Instant::now();
        if let Some(entry) = self.entries.get_mut(&key) {
            if now.saturating_duration_since(entry.inserted_at) <= QUERY_EMBED_CACHE_TTL {
                self.next_access = self.next_access.saturating_add(1);
                entry.last_used = self.next_access;
                self.hits = self.hits.saturating_add(1);
                return Some(entry.vec.clone());
            }
            self.entries.remove(&key);
        }
        self.misses = self.misses.saturating_add(1);
        None
    }

    fn insert(&mut self, profile: &str, text: &str, vec: Vec<f32>) {
        if vec.is_empty() || !vec.iter().all(|v| v.is_finite()) {
            return;
        }
        let key = Self::key(profile, text);
        let now = std::time::Instant::now();
        self.next_access = self.next_access.saturating_add(1);
        let stamp = self.next_access;
        if let Some(slot) = self.entries.get_mut(&key) {
            slot.last_used = stamp;
            slot.inserted_at = now;
            slot.vec = vec;
            return;
        }
        if self.entries.len() >= MAX_QUERY_EMBED_CACHE_ENTRIES {
            self.entries.retain(|_, e| {
                now.saturating_duration_since(e.inserted_at) <= QUERY_EMBED_CACHE_TTL
            });
        }
        if self.entries.len() >= MAX_QUERY_EMBED_CACHE_ENTRIES
            && let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, e)| e.last_used)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest_key);
        }
        self.entries.insert(
            key,
            QueryEmbeddingCacheEntry {
                last_used: stamp,
                inserted_at: now,
                vec,
            },
        );
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    fn evict_profile_other_dim(&mut self, profile: &str, expected_dim: usize) -> usize {
        let before = self.entries.len();
        self.entries
            .retain(|k, entry| k.profile != profile || entry.vec.len() == expected_dim);
        before.saturating_sub(self.entries.len())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UnitVectorSyncCacheEntry {
    book_revision: i64,
    header_count: usize,
    expected_unit_count: usize,
    verified_dimension: Option<usize>,
}

#[derive(Debug, Clone)]
struct BackgroundVectorSyncSlot {
    generation: u64,
    /// Monotonic model-ownership epoch allocated for this book when scheduled/coalesced.
    owner_epoch: u64,
    /// `None` = no follow-up dimension pass requested.
    /// `Some(None)` = follow-up generic sync requested.
    /// `Some(Some(dim))` = follow-up targeted dimension sync requested.
    pending_target_dimension: Option<Option<usize>>,
    in_flight_scope_books: BTreeSet<String>,
    /// Latest explicitly requested canonical scope queued while this slot is in flight.
    /// Replaces (never unions) prior scopes so contractions (`[A, B, C] -> [A, B]`) never
    /// permanently retain unmounted historical books.
    pending_scope_books: Option<BTreeSet<String>>,
    rerun_requested: bool,
}

#[derive(Debug, Default)]
struct BackgroundVectorSyncRegistry {
    route_cancel: CancellationToken,
    next_generation: u64,
    next_model_epoch: u64,
    slots: HashMap<(String, String), BackgroundVectorSyncSlot>,
    /// Tracks each book's most recently claimed foreground/background embedding model ownership
    /// `(scope_profile, monotonic_epoch)` so neither a delayed background task nor an older
    /// foreground request can re-register stale ownership or overwrite a newer model's graph.
    latest_model_ownership_by_book: HashMap<String, (String, u64)>,
    /// Per-book async publish/claim locks linearizing foreground model-ownership claims against
    /// background semantic-graph commits without ever holding a `std::sync::Mutex` across `.await`.
    book_publish_locks: HashMap<String, Arc<tokio::sync::Mutex<()>>>,
}

impl BackgroundVectorSyncRegistry {
    fn allocate_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        if self.next_generation == 0 {
            self.next_generation = 1;
        }
        self.next_generation
    }

    fn allocate_model_epoch(&mut self) -> u64 {
        self.next_model_epoch = self.next_model_epoch.saturating_add(1).max(1);
        self.next_model_epoch
    }

    fn book_publish_lock(&mut self, book_name: &str) -> Arc<tokio::sync::Mutex<()>> {
        Arc::clone(
            self.book_publish_locks
                .entry(book_name.to_string())
                .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(()))),
        )
    }
}

struct BackgroundVectorSyncGuard {
    registry: Arc<Mutex<BackgroundVectorSyncRegistry>>,
    entries: Vec<((String, String), u64)>,
}

impl Drop for BackgroundVectorSyncGuard {
    fn drop(&mut self) {
        let mut registry = self
            .registry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for (key, generation) in &self.entries {
            if registry
                .slots
                .get(key)
                .is_some_and(|slot| slot.generation == *generation)
            {
                registry.slots.remove(key);
            }
        }
    }
}

struct BookCompileLeaseGuard {
    in_flight: Arc<Mutex<HashSet<String>>>,
    idle_notify: Arc<tokio::sync::Notify>,
    books: Vec<String>,
}

impl Drop for BookCompileLeaseGuard {
    fn drop(&mut self) {
        if self.books.is_empty() {
            return;
        }
        {
            let mut in_flight = self
                .in_flight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for book in &self.books {
                in_flight.remove(book);
            }
        }
        self.idle_notify.notify_waiters();
    }
}

/// RAII guard marking an active foreground vector query so background unit-vector
/// micro-batches cooperatively yield local Candle embedding capacity until idle.
#[derive(Debug)]
#[must_use = "ForegroundQueryGuard must be held for the duration of the foreground vector query"]
pub(super) struct ForegroundQueryGuard {
    active: Arc<AtomicUsize>,
    idle_notify: Arc<tokio::sync::Notify>,
}

impl Drop for ForegroundQueryGuard {
    fn drop(&mut self) {
        if self.active.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.idle_notify.notify_waiters();
        }
    }
}

/// Application service orchestrating offline WorldInfo IR compilation and
/// online planned `<scene_brief>` reconstruction.
#[derive(Clone)]
pub struct WorldCompilerService {
    world_info_repository: Arc<dyn WorldInfoRepository>,
    world_compiler_repository: Arc<dyn WorldCompilerRepository>,
    vector_repository: Option<Arc<dyn VectorRepository>>,
    embedding_service: Option<Arc<EmbeddingService>>,
    remote_api: Option<Arc<WorldCompilerApi>>,
    route_cancel: CancellationToken,
    /// Tracks `(book_name, vector_scope_profile)` -> completeness metadata for books confirmed
    /// to have a 100% complete, zero-stale `wi_units:{book}` index.
    /// Cache hits verify the stored vector hash count against the vector repository, avoiding
    /// SQLite unit/body reads and embedding calls (not a strict O(1) storage scan).
    /// Cleared/invalidated on partial failure, IR mutation, purge, or dimension mismatch.
    unit_vector_sync_cache: Arc<Mutex<HashMap<(String, String), UnitVectorSyncCacheEntry>>>,
    /// Bounded process-local LRU cache mapping `(embedding_profile, sha256(query_text))` to
    /// normalized query embedding vectors (never storing raw user dialogue text in cache keys).
    /// Eliminates redundant remote embedding HTTP RTT on preview->commit, regenerations, repeated
    /// Agent search terms, and pure-acknowledgement continuations; cleared on route change or sync.
    query_embedding_cache: Arc<Mutex<QueryEmbeddingCache>>,
    /// Unified state machine tracking active non-blocking background unit-level vector sync tasks
    /// keyed by `(book_name, vector_scope_profile)`, generation ownership, and any follow-up
    /// `target_dimension` escalation queued while a task is in flight.
    background_vector_syncs: Arc<Mutex<BackgroundVectorSyncRegistry>>,
    /// Shared per-book active-compile lease registry preventing concurrent manual and background
    /// offline compiles on the same book while keeping distinct books parallel and never holding
    /// SQLite transactions across network calls. Completely decoupled from `background_vector_syncs`
    /// and `latest_model_ownership_by_book`.
    active_book_compiles: Arc<Mutex<HashSet<String>>>,
    /// Notified whenever a `BookCompileLeaseGuard` releases book lease(s) so callers/tests can
    /// await completion deterministically without polling sleeps.
    background_llm_idle_notify: Arc<tokio::sync::Notify>,
    /// Service-scoped failure isolation, bounded batch reuse, and independent call/token budget
    /// governance strictly for automatic background offline LLM compilation.
    background_llm_governance: Arc<BackgroundLlmGovernanceState>,
    /// Bounded service-instance in-memory cross-turn session snapshot & incremental scene memory
    /// strictly for live, stable, persisted `CompilerLlm` adaptive chat turns.
    turn_memory: Arc<Mutex<planner::session_memory::TurnMemoryStore>>,
    /// Lock-free monotonic ticket generator allocated BEFORE any async retrieval, I/O, or
    /// `route_identity().await` work begins so slow concurrent turns can never out-order newer
    /// committed turns.
    turn_memory_ticket_seq: Arc<AtomicU64>,
    /// Count of in-flight foreground vector query embeddings competing for the local Candle
    /// inference semaphore.
    active_foreground_queries: Arc<AtomicUsize>,
    /// Notified whenever `active_foreground_queries` drops back to zero so yielding background
    /// micro-batches resume immediately without polling.
    foreground_idle_notify: Arc<tokio::sync::Notify>,
}

impl WorldCompilerService {
    pub fn new(
        world_info_repository: Arc<dyn WorldInfoRepository>,
        world_compiler_repository: Arc<dyn WorldCompilerRepository>,
    ) -> Self {
        Self {
            world_info_repository,
            world_compiler_repository,
            vector_repository: None,
            embedding_service: None,
            remote_api: None,
            route_cancel: CancellationToken::new(),
            unit_vector_sync_cache: Arc::new(Mutex::new(HashMap::new())),
            query_embedding_cache: Arc::new(Mutex::new(QueryEmbeddingCache::default())),
            background_vector_syncs: Arc::new(Mutex::new(BackgroundVectorSyncRegistry::default())),
            active_book_compiles: Arc::new(Mutex::new(HashSet::new())),
            background_llm_idle_notify: Arc::new(tokio::sync::Notify::new()),
            background_llm_governance: Arc::new(BackgroundLlmGovernanceState::default()),
            turn_memory: Arc::new(Mutex::new(
                planner::session_memory::TurnMemoryStore::default(),
            )),
            turn_memory_ticket_seq: Arc::new(AtomicU64::new(0)),
            active_foreground_queries: Arc::new(AtomicUsize::new(0)),
            foreground_idle_notify: Arc::new(tokio::sync::Notify::new()),
        }
    }

    pub fn with_background_llm_governance_config(
        mut self,
        config: BackgroundLlmGovernanceConfig,
    ) -> Self {
        self.background_llm_governance = Arc::new(BackgroundLlmGovernanceState::new(config));
        self
    }

    #[cfg(test)]
    pub(crate) fn with_background_llm_governance_and_clock(
        mut self,
        config: BackgroundLlmGovernanceConfig,
        clock: Arc<background_llm_governance::BackgroundLlmClockFn>,
    ) -> Self {
        self.background_llm_governance =
            Arc::new(BackgroundLlmGovernanceState::with_clock(config, clock));
        self
    }

    /// Returns a safe numeric-only snapshot of automatic background LLM compilation usage,
    /// failure backoff/quarantine skips, batch reuse cache hits, and rolling budget status.
    pub fn background_llm_governance_snapshot(&self) -> BackgroundLlmGovernanceSnapshot {
        self.background_llm_governance.snapshot()
    }

    /// Returns a safe numeric-only snapshot of the service-instance in-memory cross-turn session
    /// memory store (hits, misses, commits, stale-write rejections, evictions, unit reuse counts).
    pub fn turn_memory_diagnostics_snapshot(&self) -> TurnMemoryDiagnosticsSnapshot {
        self.turn_memory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .snapshot()
    }

    /// Allocates a strictly monotonic, lock-free turn-ordering ticket BEFORE any async work
    /// (preset/history I/O, retrieval, `route_identity().await`) starts so a slow earlier turn
    /// that wakes up after a newer turn commits can never acquire a larger `start_seq` and
    /// overwrite newer session memory.
    pub fn allocate_turn_memory_ticket(&self) -> u64 {
        self.turn_memory_ticket_seq
            .fetch_add(1, Ordering::AcqRel)
            .saturating_add(1)
    }

    /// Commits a deferred cross-turn session memory snapshot produced by an eligible adaptive
    /// `CompilerLlm` chat compilation after outer budget enforcement confirmed `<scene_brief>` was
    /// not reclaimed. Returns `false` if rejected as a stale out-of-order concurrent write.
    pub fn commit_turn_memory(&self, pending: PendingTurnMemoryCommit) -> bool {
        self.turn_memory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .commit(pending)
    }

    pub(crate) fn turn_memory_store(
        &self,
    ) -> &Arc<Mutex<planner::session_memory::TurnMemoryStore>> {
        &self.turn_memory
    }

    pub fn with_vector_recall(
        mut self,
        vector_repository: Arc<dyn VectorRepository>,
        embedding_service: Arc<EmbeddingService>,
    ) -> Self {
        self.vector_repository = Some(vector_repository);
        self.embedding_service = Some(embedding_service);
        self
    }

    pub fn world_info_repository(&self) -> &Arc<dyn WorldInfoRepository> {
        &self.world_info_repository
    }

    pub fn world_compiler_repository(&self) -> &Arc<dyn WorldCompilerRepository> {
        &self.world_compiler_repository
    }

    pub fn vector_repository(&self) -> Option<&Arc<dyn VectorRepository>> {
        self.vector_repository.as_ref()
    }

    // A turn and all its background jobs share an immutable route, not mutable global settings.
    pub fn for_embedding_source(
        &self,
        source: WorldCompilerEmbeddingSource,
        api: Option<&WorldCompilerApi>,
        preview: bool,
    ) -> Self {
        let mut scoped = self.clone();
        scoped.route_cancel = self
            .background_vector_syncs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .route_cancel
            .clone();
        scoped.remote_api = None;
        if source == WorldCompilerEmbeddingSource::Local {
            return scoped;
        }
        if let Some(api) = api.filter(|a| !preview && a.embedding_model.is_some()) {
            scoped.remote_api = Some(Arc::new(api.clone()));
        } else {
            // An unconfigured remote route is lexical-only, never implicit local inference.
            scoped.embedding_service = None;
            scoped.vector_repository = None;
        }
        scoped
    }

    pub fn invalidate_embedding_route(&self) {
        let previous = {
            let mut registry = self
                .background_vector_syncs
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            std::mem::take(&mut registry.route_cancel)
        };
        previous.cancel();
        self.query_embedding_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    pub(crate) fn is_embedding_route_cancelled(&self) -> bool {
        self.route_cancel.is_cancelled()
    }

    /// Snapshots the cache generation and performs a batch lookup under a single short lock
    /// (never held across `.await`). Returns `None` if this service's embedding route has
    /// already been cancelled so stale/invalidated routes can never consume cached vectors.
    pub(crate) fn lookup_cached_query_embeddings(
        &self,
        profile: &str,
        queries: &[&str],
    ) -> Option<(u64, Vec<Option<Vec<f32>>>)> {
        if self.route_cancel.is_cancelled() {
            return None;
        }
        let mut cache = self
            .query_embedding_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.route_cancel.is_cancelled() {
            return None;
        }
        let generation = cache.generation;
        let hits = queries
            .iter()
            .map(|query| cache.get(profile, query))
            .collect();
        Some((generation, hits))
    }

    /// Writes freshly embedded query vectors back to the process-local cache ONLY if the route
    /// has not been cancelled AND the cache generation still matches `expected_gen`.
    ///
    /// In the SAME short lock, also enforces the per-profile single-dimension invariant: whenever
    /// freshly fetched vectors carry an authoritative dimension, any previously cached vectors
    /// under `profile` with a different dimension are evicted atomically (covering cross-request
    /// full-miss dimension upgrades as well as partial-hit batches).
    ///
    /// Returns `None` when writeback was rejected (cancelled route or generation mismatch), or
    /// `Some(evicted_other_dim)` when writeback succeeded.
    pub(crate) fn put_cached_query_embeddings_if_gen(
        &self,
        expected_gen: u64,
        profile: &str,
        entries: &[(&str, Vec<f32>)],
    ) -> Option<usize> {
        if self.route_cancel.is_cancelled() {
            return None;
        }
        let mut cache = self
            .query_embedding_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.route_cancel.is_cancelled() || cache.generation != expected_gen {
            return None;
        }
        let auth_dim = entries
            .iter()
            .find(|(_, vec)| !vec.is_empty() && vec.iter().all(|v| v.is_finite()))
            .map(|(_, vec)| vec.len());
        let evicted = match auth_dim {
            Some(dim) => cache.evict_profile_other_dim(profile, dim),
            None => 0,
        };
        for (text, vec) in entries {
            if auth_dim.is_none_or(|dim| vec.len() == dim) {
                cache.insert(profile, text, vec.clone());
            }
        }
        Some(evicted)
    }

    #[cfg(test)]
    pub(crate) fn query_embedding_cache_stats(&self) -> (u64, u64, usize) {
        let cache = self
            .query_embedding_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (cache.hits, cache.misses, cache.entries.len())
    }

    /// Returns the active embedding source context (profile/model/source) resolved for this
    /// service route, matching the exact vector scope used during sync and retrieval.
    pub fn active_embedding_context(&self, local: LocalEmbeddingModel) -> EmbeddingSourceContext {
        self.embedding_context(local)
    }

    /// Invalidates all in-memory runtime caches and active embedding routes after an external
    /// storage mutation (e.g. `ttsync` pull, LAN sync, or archive restore) so stale routes,
    /// unit-vector completeness assumptions, and cross-turn snapshots are never reused.
    pub fn invalidate_after_external_sync(&self) {
        self.invalidate_embedding_route();
        self.unit_vector_sync_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.turn_memory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear_snapshots();
    }

    async fn embed_units(
        &self,
        embeddings: &EmbeddingService,
        local: LocalEmbeddingModel,
        texts: Vec<String>,
        is_query: bool,
    ) -> Result<Vec<Vec<f32>>, ApplicationError> {
        tokio::select! {
            biased;
            _ = self.route_cancel.cancelled() => Err(ApplicationError::Cancelled("World compiler embedding route changed".into())),
            result = embeddings.embed_for_compiler(self.remote_api.as_deref(), local, texts, is_query) => result,
        }
    }

    fn embedding_context(&self, local: LocalEmbeddingModel) -> EmbeddingSourceContext {
        if let Some(api) = self.remote_api.as_ref()
            && let Some(model) = &api.embedding_model
        {
            return EmbeddingSourceContext {
                source: VectorSource::OpenAi,
                model: model.clone(),
                profile: format!(
                    "world-compiler:openai\nmodel={model}\nendpoint={}",
                    api.base_url
                ),
                local_model: None,
            };
        }
        EmbeddingSourceContext::local_default(local)
    }

    pub fn embedding_service(&self) -> Option<&Arc<EmbeddingService>> {
        self.embedding_service
            .as_ref()
            .filter(|_| !self.route_cancel.is_cancelled())
    }

    fn is_unit_vector_sync_cached(
        &self,
        book_name: &str,
        scope_profile: &str,
        book_revision: i64,
        header_count: usize,
    ) -> Option<UnitVectorSyncCacheEntry> {
        let guard = self
            .unit_vector_sync_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .get(&(book_name.to_string(), scope_profile.to_string()))
            .copied()
            .filter(|entry| {
                entry.book_revision == book_revision && entry.header_count == header_count
            })
    }

    fn mark_unit_vector_sync_complete(
        &self,
        book_name: &str,
        scope_profile: &str,
        book_revision: i64,
        header_count: usize,
        expected_unit_count: usize,
        verified_dimension: Option<usize>,
    ) {
        let mut guard = self
            .unit_vector_sync_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(
            (book_name.to_string(), scope_profile.to_string()),
            UnitVectorSyncCacheEntry {
                book_revision,
                header_count,
                expected_unit_count,
                verified_dimension,
            },
        );
    }

    fn invalidate_unit_vector_sync_cache(&self, book_name: &str, scope_profile: &str) {
        let mut guard = self
            .unit_vector_sync_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(&(book_name.to_string(), scope_profile.to_string()));
    }

    pub(super) fn begin_foreground_vector_query(&self) -> ForegroundQueryGuard {
        self.active_foreground_queries
            .fetch_add(1, Ordering::AcqRel);
        ForegroundQueryGuard {
            active: Arc::clone(&self.active_foreground_queries),
            idle_notify: Arc::clone(&self.foreground_idle_notify),
        }
    }

    pub(super) async fn wait_for_foreground_idle(&self) {
        if self.active_foreground_queries.load(Ordering::Acquire) == 0 {
            return;
        }
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(500);
        while self.active_foreground_queries.load(Ordering::Acquire) > 0 {
            let notified = self.foreground_idle_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.active_foreground_queries.load(Ordering::Acquire) == 0 {
                break;
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let _ = tokio::time::timeout(deadline - now, notified).await;
        }
    }

    fn invalidate_unit_vector_sync_cache_for_book(&self, book_name: &str) {
        let mut guard = self
            .unit_vector_sync_cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.retain(|(book, _), _| book != book_name);
    }

    pub(super) fn book_publish_lock(&self, book_name: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut registry = self
            .background_vector_syncs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry.book_publish_lock(book_name)
    }

    /// Linearizes foreground embedding-model ownership for `book_names` against in-flight
    /// background semantic-graph publishes by acquiring per-book async publish locks in canonical
    /// sorted order before advancing each book's monotonic `(scope_profile, epoch)` owner.
    ///
    /// Returns the per-book ownership epochs allocated to this foreground request so any later
    /// `schedule_background_unit_vector_sync_with_epochs` call can reject stale re-registration.
    pub(super) async fn claim_foreground_embedding_model_for_books(
        &self,
        book_names: &[String],
        local_model: LocalEmbeddingModel,
    ) -> HashMap<String, u64> {
        let sorted_books: Vec<String> = book_names
            .iter()
            .map(|b| b.trim())
            .filter(|b| !b.is_empty())
            .map(str::to_string)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        if sorted_books.is_empty() {
            return HashMap::new();
        }

        let scope_profile = self.embedding_context(local_model).scope("").profile;
        let locks: Vec<Arc<tokio::sync::Mutex<()>>> = {
            let mut registry = self
                .background_vector_syncs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            sorted_books
                .iter()
                .map(|book| registry.book_publish_lock(book))
                .collect()
        };

        // Acquire per-book async publish locks in strictly sorted order (deadlock-free; never
        // hold the synchronous registry mutex across `.await`).
        let mut guards = Vec::with_capacity(locks.len());
        for lock in &locks {
            guards.push(lock.lock().await);
        }

        let mut claimed = HashMap::with_capacity(sorted_books.len());
        {
            let mut registry = self
                .background_vector_syncs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for book in sorted_books {
                let epoch = registry.allocate_model_epoch();
                registry
                    .latest_model_ownership_by_book
                    .insert(book.clone(), (scope_profile.clone(), epoch));
                claimed.insert(book, epoch);
            }
        }
        drop(guards);
        claimed
    }

    pub(super) fn is_background_model_superseded_for_epoch(
        &self,
        book_name: &str,
        scope_profile: &str,
        expected_model_epoch: Option<u64>,
    ) -> bool {
        let registry = self
            .background_vector_syncs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match registry.latest_model_ownership_by_book.get(book_name) {
            Some((latest_profile, latest_epoch)) => {
                latest_profile != scope_profile
                    || expected_model_epoch.is_some_and(|exp| *latest_epoch > exp)
            }
            None => false,
        }
    }

    fn current_matching_model_epoch(
        &self,
        book_name: &str,
        scope_profile: &str,
    ) -> Option<Option<u64>> {
        let registry = self
            .background_vector_syncs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match registry.latest_model_ownership_by_book.get(book_name) {
            Some((latest_profile, latest_epoch)) if latest_profile == scope_profile => {
                Some(Some(*latest_epoch))
            }
            Some(_) => None,
            None => Some(None),
        }
    }

    #[cfg(test)]
    pub(super) fn latest_model_ownership_snapshot(&self, book_name: &str) -> Option<(String, u64)> {
        let registry = self
            .background_vector_syncs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry
            .latest_model_ownership_by_book
            .get(book_name)
            .cloned()
    }

    /// Enqueues deduplicated non-blocking background unit-level vector sync for the given
    /// `book_names` under `local_model` with active cross-book semantic scope `scope_books`.
    ///
    /// Returns the list of newly queued book names (books already in flight coalesce pending
    /// dimension escalations and scope changes cleanly without spawning duplicate tasks).
    /// Safe even if called outside a Tokio runtime (gracefully returns empty Vec with diagnostic
    /// when no handle exists).
    #[cfg(test)]
    pub(super) fn schedule_background_unit_vector_sync(
        &self,
        book_names: &[String],
        scope_books: &[String],
        local_model: LocalEmbeddingModel,
        target_dimension: Option<usize>,
        diagnostics: &mut Vec<String>,
    ) -> Vec<String> {
        self.schedule_background_unit_vector_sync_with_epochs(
            book_names,
            scope_books,
            local_model,
            target_dimension,
            None,
            diagnostics,
        )
    }

    /// Epoch-aware variant of [`Self::schedule_background_unit_vector_sync`]: when
    /// `claimed_model_epochs` is supplied by a foreground request, any book whose monotonic
    /// ownership epoch has already advanced past the caller's epoch is skipped immediately without
    /// re-registering stale model ownership or enqueuing stale work.
    pub(super) fn schedule_background_unit_vector_sync_with_epochs(
        &self,
        book_names: &[String],
        scope_books: &[String],
        local_model: LocalEmbeddingModel,
        target_dimension: Option<usize>,
        claimed_model_epochs: Option<&HashMap<String, u64>>,
        diagnostics: &mut Vec<String>,
    ) -> Vec<String> {
        if self.vector_repository.is_none()
            || self.embedding_service.is_none()
            || book_names.is_empty()
        {
            return Vec::new();
        }

        let scope_profile = self.embedding_context(local_model).scope("").profile;
        let normalized_scope: BTreeSet<String> = scope_books
            .iter()
            .map(|b| b.trim())
            .filter(|b| !b.is_empty())
            .map(str::to_string)
            .collect();

        let mut seen_books = HashSet::<&str>::new();
        let mut newly_queued = Vec::<String>::new();
        let mut to_spawn = Vec::<(String, u64, u64, Option<usize>, Vec<String>)>::new();
        let mut guard_entries = Vec::<((String, String), u64)>::new();
        {
            let mut registry = self
                .background_vector_syncs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for raw_book in book_names {
                let book_name = raw_book.trim();
                if book_name.is_empty() || !seen_books.insert(book_name) {
                    continue;
                }
                let book_owner_epoch = match claimed_model_epochs.and_then(|m| m.get(book_name)) {
                    Some(&req_epoch) => {
                        if let Some((latest_profile, latest_epoch)) =
                            registry.latest_model_ownership_by_book.get(book_name)
                            && (*latest_epoch > req_epoch
                                || (*latest_epoch == req_epoch && latest_profile != &scope_profile))
                        {
                            // Older foreground request resumed after a newer foreground request
                            // already advanced ownership: refuse to re-register or enqueue!
                            continue;
                        }
                        registry
                            .latest_model_ownership_by_book
                            .insert(book_name.to_string(), (scope_profile.clone(), req_epoch));
                        req_epoch
                    }
                    None => {
                        let epoch = registry.allocate_model_epoch();
                        registry
                            .latest_model_ownership_by_book
                            .insert(book_name.to_string(), (scope_profile.clone(), epoch));
                        epoch
                    }
                };

                let mut book_scope = normalized_scope.clone();
                book_scope.insert(book_name.to_string());

                let key = (book_name.to_string(), scope_profile.clone());
                if let Some(slot) = registry.slots.get_mut(&key) {
                    slot.owner_epoch = slot.owner_epoch.max(book_owner_epoch);
                    match target_dimension {
                        Some(dim) => {
                            slot.pending_target_dimension = Some(Some(dim));
                        }
                        None => {
                            slot.pending_target_dimension.get_or_insert(None);
                        }
                    }
                    if book_scope != slot.in_flight_scope_books {
                        slot.rerun_requested = true;
                    }
                    slot.pending_scope_books = Some(book_scope);
                } else {
                    let generation = registry.allocate_generation();
                    let initial_scope_vec: Vec<String> = book_scope.iter().cloned().collect();
                    registry.slots.insert(
                        key.clone(),
                        BackgroundVectorSyncSlot {
                            generation,
                            owner_epoch: book_owner_epoch,
                            pending_target_dimension: None,
                            in_flight_scope_books: book_scope,
                            pending_scope_books: None,
                            rerun_requested: false,
                        },
                    );
                    newly_queued.push(book_name.to_string());
                    to_spawn.push((
                        book_name.to_string(),
                        generation,
                        book_owner_epoch,
                        target_dimension,
                        initial_scope_vec,
                    ));
                    guard_entries.push((key, generation));
                }
            }
        }

        if to_spawn.is_empty() {
            return Vec::new();
        }

        let guard = BackgroundVectorSyncGuard {
            registry: Arc::clone(&self.background_vector_syncs),
            entries: guard_entries,
        };

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            drop(guard);
            diagnostics.push(format!(
                "vector: background_sync_skipped_no_runtime=[{}]",
                newly_queued.join(", ")
            ));
            return Vec::new();
        };

        let service = self.clone();
        let task_scope_profile = scope_profile;
        handle.spawn(async move {
            let _guard = guard;
            let mut pending_work = to_spawn;
            while !pending_work.is_empty() {
                // Phase 1: Sync unit vectors across every book in this wave so multi-book
                // batches populate all sibling vector indices before semantic vector linking runs.
                let mut sync_clean_flags = Vec::<bool>::with_capacity(pending_work.len());
                for (book, _, _, current_dim, _) in &pending_work {
                    let mut bg_diags = Vec::new();
                    let sync_clean = match service
                        .sync_unit_vectors_for_books_with_mode(
                            std::slice::from_ref(book),
                            local_model,
                            *current_dim,
                            true,
                            &mut bg_diags,
                        )
                        .await
                    {
                        Ok(_) => {
                            let had_abort_or_degrade = bg_diags.iter().any(|d| {
                                d.contains("background_sync_aborted_stale")
                                    || d.contains("unit_vector_sync_degraded")
                            });
                            if !bg_diags.is_empty() {
                                warn!(
                                    book = %book,
                                    target_dimension = ?current_dim,
                                    diagnostics = ?bg_diags,
                                    "world_compiler: background unit-vector sync completed with diagnostics"
                                );
                            }
                            !had_abort_or_degrade
                        }
                        Err(err) => {
                            warn!(
                                book = %book,
                                target_dimension = ?current_dim,
                                error = %sanitize_error_for_log(&err),
                                "world_compiler: background unit-vector sync failed"
                            );
                            false
                        }
                    };
                    sync_clean_flags.push(sync_clean);
                }

                // Phase 2: Complete full-scope semantic vector linking (and finalize any
                // co-scoped siblings whose profile was left deferred while waiting on this book's
                // unit vectors) while still holding the in-flight slots.
                for ((book, generation, owner_epoch, _, run_scope_books), sync_clean) in
                    pending_work.iter().zip(sync_clean_flags)
                {
                    let key = (book.clone(), task_scope_profile.clone());
                    let (has_pending_followup, effective_owner_epoch) = {
                        let registry = service
                            .background_vector_syncs
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        match registry.slots.get(&key) {
                            Some(slot) if slot.generation == *generation => (
                                slot.pending_target_dimension.is_some() || slot.rerun_requested,
                                slot.owner_epoch.max(*owner_epoch),
                            ),
                            _ => (false, *owner_epoch),
                        }
                    };
                    if !sync_clean
                        || has_pending_followup
                        || service.is_background_model_superseded_for_epoch(
                            book,
                            &task_scope_profile,
                            Some(effective_owner_epoch),
                        )
                    {
                        continue;
                    }

                    // Bind this background task strictly to its original `run_scope_books` so a
                    // delayed older-model task can NEVER silently rebind to a newer active scope
                    // via `&[]`. For standalone single-book syncs (`run_scope_books.len() <= 1`),
                    // follow the book's persisted multi-book scope ONLY if its model profile is
                    // still unlinked/deferred (`""`) or already matches `task_scope_profile`.
                    let primary_scope: Vec<String> = if run_scope_books.len() > 1 {
                        run_scope_books.clone()
                    } else if let Ok(states) = service
                        .world_compiler_repository
                        .list_book_graph_states(std::slice::from_ref(book))
                        .await
                        && let Some(state) = states.into_iter().find(|s| s.book_name == *book)
                        && state.is_complete()
                        && !state.scope_books.is_empty()
                        && (state.vector_linked_model_profile.is_empty()
                            || state.vector_linked_model_profile == task_scope_profile)
                    {
                        state.scope_books
                    } else {
                        run_scope_books.clone()
                    };

                    if !primary_scope.is_empty() {
                        service
                            .run_background_semantic_vector_linking_with_cas_retry(
                                book,
                                &primary_scope,
                                local_model,
                                Some(effective_owner_epoch),
                            )
                            .await;
                    }

                    let has_pending_followup_after_link = {
                        let registry = service
                            .background_vector_syncs
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        registry.slots.get(&key).is_some_and(|slot| {
                            slot.generation == *generation
                                && (slot.pending_target_dimension.is_some() || slot.rerun_requested)
                        })
                    };
                    if has_pending_followup_after_link
                        || service.is_background_model_superseded_for_epoch(
                            book,
                            &task_scope_profile,
                            Some(effective_owner_epoch),
                        )
                    {
                        continue;
                    }

                    // Sibling finalization:
                    // - Multi-book tasks (`run_scope_books.len() > 1`) only ever touch siblings
                    //   explicitly present in `run_scope_books` (never stray scopes from other
                    //   characters/models).
                    // - Standalone single-book syncs (`run_scope_books.len() <= 1`) may also
                    //   discover co-scoped siblings whose profile was left deferred (`""`) while
                    //   waiting on this book's unit vectors.
                    // In BOTH cases, sibling finalization NEVER touches a sibling whose model
                    // ownership has moved away from `task_scope_profile`, NEVER overwrites a
                    // sibling already linked under a different non-empty model profile, and ALWAYS
                    // passes the sibling's explicit verified `scope_books` (never `&[]`).
                    let mut sibling_set = BTreeSet::<String>::new();
                    for scoped in run_scope_books {
                        let trimmed = scoped.trim();
                        if !trimmed.is_empty() && trimmed != book.as_str() {
                            sibling_set.insert(trimmed.to_string());
                        }
                    }
                    if run_scope_books.len() <= 1 {
                        match service
                            .world_compiler_repository
                            .list_books_with_graph_scope_referencing(std::slice::from_ref(book))
                            .await
                        {
                            Ok(referencing_books) => {
                                for sibling in referencing_books {
                                    let trimmed = sibling.trim();
                                    if !trimmed.is_empty() && trimmed != book.as_str() {
                                        sibling_set.insert(trimmed.to_string());
                                    }
                                }
                            }
                            Err(err) => {
                                warn!(
                                    book = %book,
                                    error = %sanitize_error_for_log(&ApplicationError::from(err)),
                                    "world_compiler: failed to list co-scoped sibling books for background vector linking"
                                );
                            }
                        }
                    }

                    if !sibling_set.is_empty() {
                        let sibling_books: Vec<String> = sibling_set.into_iter().collect();
                        let run_scope_set: BTreeSet<String> = run_scope_books
                            .iter()
                            .map(|s| s.trim())
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                            .collect();
                        match service
                            .world_compiler_repository
                            .list_book_graph_states(&sibling_books)
                            .await
                        {
                            Ok(sibling_states) => {
                                for state in sibling_states {
                                    if !state.is_complete() {
                                        continue;
                                    }
                                    let Some(sibling_expected_epoch) = service
                                        .current_matching_model_epoch(
                                            &state.book_name,
                                            &task_scope_profile,
                                        )
                                    else {
                                        continue;
                                    };
                                    // Only finalize co-scoped siblings whose profile was left
                                    // deferred/unlinked (`""`), never one already linked to a
                                    // different embedding model.
                                    let sibling_still_references_book =
                                        state.scope_books.iter().any(|s| s == book);
                                    let profile_is_deferred =
                                        state.vector_linked_model_profile.is_empty();
                                    let scope_matches_task = if run_scope_books.len() > 1 {
                                        let state_scope_set: BTreeSet<String> = state
                                            .scope_books
                                            .iter()
                                            .map(|s| s.trim())
                                            .filter(|s| !s.is_empty())
                                            .map(str::to_string)
                                            .collect();
                                        state_scope_set == run_scope_set
                                    } else {
                                        true
                                    };
                                    if sibling_still_references_book
                                        && profile_is_deferred
                                        && scope_matches_task
                                    {
                                        service
                                            .run_background_semantic_vector_linking_with_cas_retry(
                                                &state.book_name,
                                                &state.scope_books,
                                                local_model,
                                                sibling_expected_epoch,
                                            )
                                            .await;
                                    }
                                }
                            }
                            Err(err) => {
                                warn!(
                                    book = %book,
                                    error = %sanitize_error_for_log(&ApplicationError::from(err)),
                                    "world_compiler: failed to load sibling graph states for background vector linking"
                                );
                            }
                        }
                    }
                }

                // Phase 3: Drain any queued dimension escalations or scope changes; otherwise
                // release the book's slot.
                let mut next_work = Vec::<(String, u64, u64, Option<usize>, Vec<String>)>::new();
                {
                    let mut registry = service
                        .background_vector_syncs
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    for (book, generation, _, _, _) in pending_work {
                        let key = (book.clone(), task_scope_profile.clone());
                        match registry.slots.get_mut(&key) {
                            Some(slot) if slot.generation == generation => {
                                let pending_dim = slot.pending_target_dimension.take();
                                let pending_rerun = std::mem::take(&mut slot.rerun_requested);
                                if let Some(pending_scope) = slot.pending_scope_books.take() {
                                    slot.in_flight_scope_books = pending_scope;
                                }
                                if pending_dim.is_some() || pending_rerun {
                                    let next_dim = pending_dim.flatten();
                                    let next_scope: Vec<String> =
                                        slot.in_flight_scope_books.iter().cloned().collect();
                                    next_work.push((
                                        book,
                                        generation,
                                        slot.owner_epoch,
                                        next_dim,
                                        next_scope,
                                    ));
                                } else {
                                    registry.slots.remove(&key);
                                }
                            }
                            _ => {}
                        }
                    }
                }
                pending_work = next_work;
            }
        });

        diagnostics.push(format!(
            "vector: background_sync_queued=[{}]",
            newly_queued.join(", ")
        ));
        newly_queued
    }

    async fn run_background_semantic_vector_linking_with_cas_retry(
        &self,
        book_name: &str,
        scope_books: &[String],
        local_model: LocalEmbeddingModel,
        expected_model_epoch: Option<u64>,
    ) {
        let cas_marker = format!("semantic_graph_background_cas_conflict[{book_name}]");
        let scope_profile = self.embedding_context(local_model).scope("").profile;
        for attempt in 0..2 {
            let mut link_diags = Vec::new();
            match self
                .complete_background_semantic_vector_linking_for_book_with_epoch(
                    book_name,
                    scope_books,
                    local_model,
                    expected_model_epoch,
                    &mut link_diags,
                )
                .await
            {
                Ok(_) => {
                    let had_cas_conflict = link_diags.iter().any(|d| d.contains(&cas_marker));
                    if !link_diags.is_empty() {
                        warn!(
                            book = %book_name,
                            attempt,
                            diagnostics = ?link_diags,
                            "world_compiler: background semantic vector linking completed with diagnostics"
                        );
                    }
                    if !had_cas_conflict {
                        break;
                    }
                    let has_pending_followup = {
                        let registry = self
                            .background_vector_syncs
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        registry
                            .slots
                            .get(&(book_name.to_string(), scope_profile.clone()))
                            .is_some_and(|slot| {
                                slot.pending_target_dimension.is_some() || slot.rerun_requested
                            })
                    };
                    if has_pending_followup {
                        break;
                    }
                }
                Err(err) => {
                    warn!(
                        book = %book_name,
                        attempt,
                        error = %sanitize_error_for_log(&err),
                        "world_compiler: background semantic vector linking failed"
                    );
                    break;
                }
            }
        }
    }

    /// Returns `true` while any background unit-level vector sync task is still running.
    pub fn has_in_flight_unit_vector_syncs(&self) -> bool {
        let registry = self
            .background_vector_syncs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        !registry.slots.is_empty()
    }

    pub(super) fn is_book_unit_vector_sync_in_flight(
        &self,
        book_name: &str,
        scope_profile: &str,
    ) -> bool {
        let registry = self
            .background_vector_syncs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        registry
            .slots
            .contains_key(&(book_name.to_string(), scope_profile.to_string()))
    }

    fn try_acquire_book_compile_lease(&self, book_name: &str) -> Option<BookCompileLeaseGuard> {
        let trimmed = book_name.trim();
        if trimmed.is_empty() {
            return None;
        }
        let acquired = {
            let mut in_flight = self
                .active_book_compiles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            in_flight.insert(trimmed.to_string())
        };
        acquired.then(|| BookCompileLeaseGuard {
            in_flight: Arc::clone(&self.active_book_compiles),
            idle_notify: Arc::clone(&self.background_llm_idle_notify),
            books: vec![trimmed.to_string()],
        })
    }

    fn acquire_available_book_compile_leases(
        &self,
        book_names: &[String],
    ) -> Option<(Vec<String>, BookCompileLeaseGuard)> {
        let mut newly_leased = Vec::<String>::new();
        {
            let mut in_flight = self
                .active_book_compiles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for raw_book in book_names {
                let book_name = raw_book.trim();
                if book_name.is_empty() {
                    continue;
                }
                if in_flight.insert(book_name.to_string()) {
                    newly_leased.push(book_name.to_string());
                }
            }
        }
        if newly_leased.is_empty() {
            return None;
        }
        let guard = BookCompileLeaseGuard {
            in_flight: Arc::clone(&self.active_book_compiles),
            idle_notify: Arc::clone(&self.background_llm_idle_notify),
            books: newly_leased.clone(),
        };
        Some((newly_leased, guard))
    }

    /// Inspects live headers and compiled IR records for `book_names` (zero entry body reads)
    /// and schedules deduplicated non-blocking background offline LLM semantic compilation ONLY
    /// for books that still contain at least one eligible foreground `LocalHeuristic` entry with
    /// `token_count > 220` and are not already leased by an active background or manual compile.
    pub async fn maybe_schedule_background_llm_compile(
        &self,
        book_names: &[String],
        local_model: LocalEmbeddingModel,
        llm: Arc<dyn WorldCompilerLlmClient>,
        diagnostics: &mut Vec<String>,
    ) -> Vec<String> {
        let mut seen_books = HashSet::<String>::new();
        let mut unique_books = Vec::<String>::new();
        {
            let in_flight = self
                .active_book_compiles
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            for raw in book_names {
                let trimmed = raw.trim();
                if !trimmed.is_empty()
                    && !in_flight.contains(trimmed)
                    && seen_books.insert(trimmed.to_string())
                {
                    unique_books.push(trimmed.to_string());
                }
            }
        }
        if unique_books.is_empty() {
            return Vec::new();
        }

        let headers = match self
            .world_info_repository
            .list_entry_headers_for_books(&unique_books)
            .await
        {
            Ok(headers) => headers,
            Err(err) => {
                diagnostics.push(format!(
                    "background_llm_compile_check_headers_error: {}",
                    sanitize_error_for_log(&ApplicationError::from(err))
                ));
                return Vec::new();
            }
        };
        if headers.is_empty() {
            return Vec::new();
        }

        let compiled_entries = match self
            .world_compiler_repository
            .list_compiled_entries(&unique_books)
            .await
        {
            Ok(entries) => entries,
            Err(err) => {
                diagnostics.push(format!(
                    "background_llm_compile_check_entries_error: {}",
                    sanitize_error_for_log(&ApplicationError::from(err))
                ));
                return Vec::new();
            }
        };
        if compiled_entries.is_empty() {
            return Vec::new();
        }

        let compiled_by_key: HashMap<(&str, i64), _> = compiled_entries
            .iter()
            .map(|rec| ((rec.book_name.as_str(), rec.uid), rec))
            .collect();

        let model_route = llm.route_identity().await;
        let now_ms = self.background_llm_governance.now_ms();
        let mut books_needing_set = HashSet::<&str>::new();
        let mut allow_entries_by_book = HashMap::<&str, usize>::new();
        let mut cooldown_by_book = HashMap::<&str, usize>::new();
        let mut quarantined_by_book = HashMap::<&str, usize>::new();
        for header in &headers {
            if header.disabled || header.token_count <= BACKGROUND_LLM_UPGRADE_TOKEN_THRESHOLD {
                continue;
            }
            let Some(rec) = compiled_by_key.get(&(header.book_name.as_str(), header.uid)) else {
                continue;
            };
            if rec.compiler_mode == CompilerSourceMode::LocalHeuristic
                && rec.audience == EntryAudience::Foreground
                && rec.role_kind != EntrySemanticRole::AssetComponent
                && rec.guarded_external_predicate.is_none()
            {
                let key = BackgroundEntryKey {
                    book_name: header.book_name.clone(),
                    uid: header.uid,
                    content_fingerprint: header_governance_fingerprint(header, Some(rec)),
                    model_route: model_route.clone(),
                };
                match self
                    .background_llm_governance
                    .check_entry_gate(&key, now_ms)
                {
                    BackgroundEntryGate::Allow => {
                        books_needing_set.insert(header.book_name.as_str());
                        *allow_entries_by_book
                            .entry(header.book_name.as_str())
                            .or_default() += 1;
                    }
                    BackgroundEntryGate::SkipCooldown => {
                        *cooldown_by_book
                            .entry(header.book_name.as_str())
                            .or_default() += 1;
                    }
                    BackgroundEntryGate::SkipQuarantined => {
                        *quarantined_by_book
                            .entry(header.book_name.as_str())
                            .or_default() += 1;
                    }
                }
            }
        }

        // Only account pre-check skips for books that will NOT be spawned into
        // `compile_books_with_governance`, avoiding double-counting when a sibling entry
        // schedules the book and `compile_books_with_governance` enforces per-entry gates.
        let mut skipped_unscheduled_cooldown = 0usize;
        let mut skipped_unscheduled_quarantined = 0usize;
        for (book, count) in &cooldown_by_book {
            if !books_needing_set.contains(book) {
                skipped_unscheduled_cooldown += *count;
            }
        }
        for (book, count) in &quarantined_by_book {
            if !books_needing_set.contains(book) {
                skipped_unscheduled_quarantined += *count;
            }
        }
        self.background_llm_governance
            .record_skipped_cooldown(skipped_unscheduled_cooldown);
        self.background_llm_governance
            .record_skipped_quarantined(skipped_unscheduled_quarantined);

        let books_needing_upgrade: Vec<String> = unique_books
            .into_iter()
            .filter(|book| books_needing_set.contains(book.as_str()))
            .collect();
        if books_needing_upgrade.is_empty() {
            if skipped_unscheduled_cooldown > 0 || skipped_unscheduled_quarantined > 0 {
                diagnostics.push(format!(
                    "background_llm_compile_skipped: cooldown={skipped_unscheduled_cooldown} quarantined={skipped_unscheduled_quarantined}"
                ));
                diagnostics.push(
                    self.background_llm_governance
                        .format_safe_usage_diagnostic(),
                );
            }
            return Vec::new();
        }

        if let Err(deferral) = self
            .background_llm_governance
            .check_window_capacity(now_ms, offline_compiler::LLM_BATCH_MAX_TOKENS as usize)
        {
            let deferred_entries: usize = books_needing_upgrade
                .iter()
                .map(|b| allow_entries_by_book.get(b.as_str()).copied().unwrap_or(1))
                .sum();
            self.background_llm_governance
                .record_deferred_budget_entries(deferred_entries);
            diagnostics.push(format!(
                "background_llm_compile_deferred: reason={} deferred_entries={deferred_entries}",
                deferral.safe_reason()
            ));
            diagnostics.push(
                self.background_llm_governance
                    .format_safe_usage_diagnostic(),
            );
            return Vec::new();
        }

        let queued = self.schedule_background_llm_compile_with_route(
            &books_needing_upgrade,
            local_model,
            llm,
            Some(model_route),
            diagnostics,
        );
        diagnostics.push(
            self.background_llm_governance
                .format_safe_usage_diagnostic(),
        );
        queued
    }

    /// Enqueues deduplicated non-blocking background offline LLM semantic compilation for
    /// `book_names` without blocking chat TTFT or disturbing embedding-model ownership /
    /// unit-vector sync state.
    ///
    /// Returns the list of newly queued book names (books already in flight are skipped).
    /// Gracefully degrades with `"background_llm_compile_skipped: no_tokio_runtime"` when
    /// called outside a Tokio runtime.
    #[cfg(test)]
    pub(super) fn schedule_background_llm_compile(
        &self,
        book_names: &[String],
        local_model: LocalEmbeddingModel,
        llm: Arc<dyn WorldCompilerLlmClient>,
        diagnostics: &mut Vec<String>,
    ) -> Vec<String> {
        self.schedule_background_llm_compile_with_route(
            book_names,
            local_model,
            llm,
            None,
            diagnostics,
        )
    }

    fn schedule_background_llm_compile_with_route(
        &self,
        book_names: &[String],
        local_model: LocalEmbeddingModel,
        llm: Arc<dyn WorldCompilerLlmClient>,
        pre_resolved_route: Option<String>,
        diagnostics: &mut Vec<String>,
    ) -> Vec<String> {
        if book_names.is_empty() {
            return Vec::new();
        }

        let Some((newly_queued, guard)) = self.acquire_available_book_compile_leases(book_names)
        else {
            return Vec::new();
        };

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            drop(guard);
            diagnostics.push("background_llm_compile_skipped: no_tokio_runtime".to_string());
            return Vec::new();
        };

        let service = self.clone();
        let queued_books = newly_queued.clone();
        handle.spawn(async move {
            let _guard = guard;
            let now_ms = service.background_llm_governance.now_ms();
            if let Err(deferral) = service
                .background_llm_governance
                .check_window_capacity(now_ms, offline_compiler::LLM_BATCH_MAX_TOKENS as usize)
            {
                service
                    .background_llm_governance
                    .record_deferred_budget_entries(queued_books.len());
                warn!(
                    books = ?queued_books,
                    reason = %deferral.safe_reason(),
                    usage = %service.background_llm_governance.format_safe_usage_diagnostic(),
                    "world_compiler: background LLM semantic compile deferred by budget window"
                );
                return;
            }
            let model_route = match pre_resolved_route {
                Some(route) => route,
                None => llm.route_identity().await,
            };
            let run_governance = service.background_llm_governance.begin_run(model_route);
            let options = CompileBooksOptions {
                use_llm: true,
                force_recompile: false,
                max_concurrency: 3,
                sync_unit_vectors: false,
                local_embedding_model: local_model,
            };
            match service
                .compile_books_with_governance(
                    &queued_books,
                    &options,
                    &HashMap::new(),
                    None,
                    Some(llm.as_ref()),
                    Some(run_governance),
                )
                .await
            {
                Ok(report) => {
                    if !report.diagnostics.is_empty() {
                        warn!(
                            books = ?queued_books,
                            compiled_llm = report.entries_compiled_llm,
                            skipped_cached = report.entries_skipped_cached,
                            usage = %service.background_llm_governance.format_safe_usage_diagnostic(),
                            diagnostics = ?report.diagnostics,
                            "world_compiler: background LLM semantic compile completed with diagnostics"
                        );
                    }
                }
                Err(err) => {
                    warn!(
                        books = ?queued_books,
                        error = %sanitize_error_for_log(&err),
                        usage = %service.background_llm_governance.format_safe_usage_diagnostic(),
                        "world_compiler: background LLM semantic compile failed"
                    );
                }
            }
        });

        diagnostics.push(format!(
            "background_llm_compile_queued=[{}]",
            newly_queued.join(", ")
        ));
        newly_queued
    }

    /// Inspects World Compiler IR & unit-vector status per book using header-only metadata reads.
    ///
    /// Never loads full entry bodies, never invokes any embedding model or network endpoint, and
    /// never exposes secrets or raw credentialed URLs.
    pub async fn inspect_compiler_status(
        &self,
        settings: &WorldCompilerSettings,
        settings_repository: Option<&dyn SettingsRepository>,
        books: Option<&[String]>,
    ) -> Result<WorldCompilerStatusSnapshot, ApplicationError> {
        let mode = settings
            .mode
            .as_deref()
            .and_then(WorldCompilerSettings::normalize_mode)
            .unwrap_or("legacy")
            .to_string();
        let embedding_source = match settings.embedding_source {
            WorldCompilerEmbeddingSource::Remote => "remote".to_string(),
            WorldCompilerEmbeddingSource::Local => "local".to_string(),
        };
        let local_model =
            parse_world_compiler_local_embedding_model(&settings.local_embedding_model);
        let embedding_model = match settings.embedding_source {
            WorldCompilerEmbeddingSource::Remote => settings
                .api
                .as_ref()
                .and_then(|a| a.embedding_model.as_deref())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            WorldCompilerEmbeddingSource::Local => {
                let configured = settings.local_embedding_model.trim();
                Some(if configured.is_empty() {
                    local_model.id().to_string()
                } else {
                    configured.to_string()
                })
            }
        };
        let remote_api_configured = is_remote_compiler_api_configured(settings.api.as_ref());
        let resolved_llm_route =
            resolve_manual_compiler_llm_route(settings, settings_repository).await?;
        let llm_route_source = resolved_llm_route.route_source().to_string();
        let llm_route_label = resolved_llm_route.route_label();

        let gov = self.background_llm_governance_snapshot();
        let background_governance = WorldCompilerGovernanceStatus {
            total_llm_calls: gov.total_llm_calls,
            total_succeeded_entries: gov.total_succeeded_entries,
            total_failed_entries: gov.total_failed_entries,
            total_deferred_budget_entries: gov.total_deferred_budget_entries,
            window_calls_used: gov.window_calls_used,
            window_calls_limit: gov.window_calls_limit,
            window_tokens_used: gov.window_tokens_used,
            window_tokens_limit: gov.window_tokens_limit,
            active_quarantined_entries: gov.active_quarantined_entries,
        };

        let target_books: Vec<String> = {
            let mut requested = Vec::<String>::new();
            if let Some(list) = books {
                let mut seen = HashSet::<String>::new();
                for raw in list {
                    let trimmed = raw.trim();
                    if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                        requested.push(trimmed.to_string());
                    }
                }
            }
            if !requested.is_empty() {
                requested
            } else {
                let mut metas = self.world_info_repository.list_world_books_meta().await?;
                metas.sort_by(|a, b| a.name.cmp(&b.name));
                let mut seen = HashSet::<String>::new();
                metas
                    .into_iter()
                    .filter_map(|meta| {
                        let trimmed = meta.name.trim();
                        if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                            Some(trimmed.to_string())
                        } else {
                            None
                        }
                    })
                    .collect()
            }
        };

        if target_books.is_empty() {
            return Ok(WorldCompilerStatusSnapshot {
                mode,
                embedding_source,
                embedding_model,
                remote_api_configured,
                llm_route_source,
                llm_route_label,
                offline_llm_compile_enabled: settings.offline_llm_compile_enabled,
                auto_vector_index_enabled: settings.auto_vector_index_enabled,
                background_governance,
                books: Vec::new(),
            });
        }

        let headers = self
            .world_info_repository
            .list_entry_headers_for_books(&target_books)
            .await?;
        let compiled_entries = self
            .world_compiler_repository
            .list_compiled_entries(&target_books)
            .await?;
        let compiled_units = self
            .world_compiler_repository
            .list_compiled_units(&target_books)
            .await?;
        let manifests = self
            .world_compiler_repository
            .list_book_manifests(&target_books)
            .await?;

        let mut headers_by_book: HashMap<&str, Vec<&WorldEntryHeader>> =
            HashMap::with_capacity(target_books.len());
        for header in &headers {
            headers_by_book
                .entry(header.book_name.as_str())
                .or_default()
                .push(header);
        }

        let compiled_by_key: HashMap<(&str, i64), &CompiledEntryRecord> = compiled_entries
            .iter()
            .map(|rec| ((rec.book_name.as_str(), rec.uid), rec))
            .collect();

        let mut units_by_book: HashMap<&str, Vec<&CompiledUnit>> =
            HashMap::with_capacity(target_books.len());
        for unit in &compiled_units {
            units_by_book
                .entry(unit.book_name.as_str())
                .or_default()
                .push(unit);
        }

        let manifests_by_book: HashMap<&str, &CompiledBookManifest> = manifests
            .iter()
            .map(|manifest| (manifest.book_name.as_str(), manifest))
            .collect();

        let effective_remote_api = settings.api.as_ref().and_then(|a| {
            let valid = llm_client::validate_secondary_compiler_api(a).ok()?;
            valid
                .embedding_model
                .as_deref()
                .is_some_and(|m| !m.trim().is_empty())
                .then_some(valid)
        });
        let scoped = self.for_embedding_source(
            settings.embedding_source,
            effective_remote_api.as_ref(),
            false,
        );
        let embed_ctx = scoped.embedding_context(local_model);
        let vector_repo = scoped.vector_repository();

        let mut book_statuses = Vec::with_capacity(target_books.len());
        for book_name in &target_books {
            let book_headers = headers_by_book
                .get(book_name.as_str())
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let total_entries = book_headers.len();
            let mut enabled_entries = 0usize;
            let mut llm_compiled_entries = 0usize;
            let mut local_compiled_entries = 0usize;
            let mut uncompiled_entries = 0usize;
            let mut last_compiled_at_ms = manifests_by_book
                .get(book_name.as_str())
                .map_or(0, |m| m.updated_at_ms);

            let mut fresh_entries_by_uid: HashMap<i64, (&WorldEntryHeader, &CompiledEntryRecord)> =
                HashMap::with_capacity(book_headers.len());
            for header in book_headers {
                if !header.disabled {
                    enabled_entries += 1;
                }
                match compiled_by_key.get(&(book_name.as_str(), header.uid)) {
                    Some(rec) if offline_compiler::is_header_record_fresh(header, rec) => {
                        fresh_entries_by_uid.insert(header.uid, (header, *rec));
                        last_compiled_at_ms = last_compiled_at_ms.max(rec.compiled_at_ms);
                        match rec.compiler_mode {
                            CompilerSourceMode::LlmCompiled => llm_compiled_entries += 1,
                            CompilerSourceMode::LocalHeuristic
                            | CompilerSourceMode::AcuImported => local_compiled_entries += 1,
                        }
                    }
                    _ => uncompiled_entries += 1,
                }
            }

            let fresh_live_units: Vec<(&CompiledUnit, &WorldEntryHeader, &CompiledEntryRecord)> =
                units_by_book
                    .get(book_name.as_str())
                    .map(|units| {
                        units
                            .iter()
                            .copied()
                            .filter_map(|unit| {
                                let &(header, rec) = fresh_entries_by_uid.get(&unit.uid)?;
                                (unit.content_sha256 == header.content_sha256)
                                    .then_some((unit, header, rec))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
            let compiled_units_count = fresh_live_units.len();

            let mut eligible_hashes = HashSet::<i64>::with_capacity(compiled_units_count);
            for (unit, header, rec) in &fresh_live_units {
                if offline_compiler::is_unit_eligible_for_unit_vector(unit, header, rec) {
                    eligible_hashes
                        .insert(offline_compiler::compute_unit_vector_hash(unit, header));
                }
            }
            let vector_eligible_units = eligible_hashes.len();

            let vectorized_units = if vector_eligible_units == 0 {
                0
            } else if let Some(repo) = vector_repo {
                let scope =
                    embed_ctx.scope(&offline_compiler::unit_vector_collection_id(book_name));
                let stored_hashes: HashSet<i64> = match repo.list_hashes(&scope).await {
                    Ok(hashes) => hashes.into_iter().collect(),
                    Err(DomainError::NotFound(_)) => HashSet::new(),
                    Err(err) => {
                        warn!(
                            book = %book_name,
                            error = %sanitize_error_for_log(&ApplicationError::from(err)),
                            "world_compiler: inspect_compiler_status failed to list unit vector hashes"
                        );
                        HashSet::new()
                    }
                };
                if stored_hashes.is_empty() {
                    0
                } else {
                    eligible_hashes
                        .iter()
                        .filter(|hash| stored_hashes.contains(hash))
                        .count()
                }
            } else {
                0
            };

            let book_role = manifests_by_book
                .get(book_name.as_str())
                .map(|m| m.book_role.clone())
                .unwrap_or_default();

            book_statuses.push(WorldCompilerBookStatus {
                book_name: book_name.clone(),
                total_entries,
                enabled_entries,
                llm_compiled_entries,
                local_compiled_entries,
                uncompiled_entries,
                compiled_units: compiled_units_count,
                vector_eligible_units,
                vectorized_units,
                book_role,
                last_compiled_at_ms,
            });
        }

        Ok(WorldCompilerStatusSnapshot {
            mode,
            embedding_source,
            embedding_model,
            remote_api_configured,
            llm_route_source,
            llm_route_label,
            offline_llm_compile_enabled: settings.offline_llm_compile_enabled,
            auto_vector_index_enabled: settings.auto_vector_index_enabled,
            background_governance,
            books: book_statuses,
        })
    }

    /// Manually compiles a single WorldInfo book using the configured embedding route without
    /// automatic background governance call/token caps.
    ///
    /// Acquires an exclusive per-book compile lease shared with automatic background compiles so
    /// manual and background jobs can never race or double-bill on the same book.
    pub async fn compile_book_manual(
        &self,
        book_name: &str,
        settings: &WorldCompilerSettings,
        use_llm: bool,
        force_recompile: bool,
        sync_vectors: bool,
        llm: Option<&dyn WorldCompilerLlmClient>,
    ) -> Result<CompileBooksReport, ApplicationError> {
        let trimmed_book = book_name.trim();
        if trimmed_book.is_empty() {
            return Err(ApplicationError::ValidationError(
                "Book name is required".to_string(),
            ));
        }

        if use_llm {
            if let Some(raw_api) = settings.api.as_ref()
                && let Err(reason) = llm_client::validate_secondary_compiler_api(raw_api)
            {
                return Err(ApplicationError::ValidationError(format!(
                    "World Compiler secondary API configuration is invalid: {reason}"
                )));
            }
            if llm.is_none() {
                return Err(ApplicationError::ValidationError(
                    "No valid LLM model is configured for manual semantic compilation.".to_string(),
                ));
            }
        }

        let Some(_lease_guard) = self.try_acquire_book_compile_lease(trimmed_book) else {
            return Err(ApplicationError::ValidationError(format!(
                "Book '{trimmed_book}' is already being compiled; please wait for the active compile job to finish."
            )));
        };

        let local_embedding_model =
            parse_world_compiler_local_embedding_model(&settings.local_embedding_model);
        let normalized_remote_api = if settings.embedding_source
            == WorldCompilerEmbeddingSource::Remote
            && is_remote_compiler_api_configured(settings.api.as_ref())
            && settings
                .api
                .as_ref()
                .and_then(|a| a.embedding_model.as_deref())
                .is_some_and(|m| !m.trim().is_empty())
        {
            let mut cloned = settings.api.clone().expect("checked configured remote api");
            cloned.normalize()?;
            Some(cloned)
        } else {
            None
        };

        let scoped = self.for_embedding_source(
            settings.embedding_source,
            normalized_remote_api.as_ref(),
            false,
        );
        let options = CompileBooksOptions {
            use_llm,
            force_recompile,
            max_concurrency: 3,
            sync_unit_vectors: sync_vectors,
            local_embedding_model,
        };
        scoped
            .compile_books(&[trimmed_book.to_string()], &options, llm)
            .await
    }

    /// Returns `true` while any background or manual offline compile lease is currently held.
    #[cfg(test)]
    pub(super) fn has_in_flight_background_llm_compile(&self) -> bool {
        let in_flight = self
            .active_book_compiles
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        !in_flight.is_empty()
    }

    /// Deterministically awaits completion of all currently in-flight background offline LLM
    /// compile tasks without polling sleeps.
    #[cfg(test)]
    pub(crate) async fn wait_for_background_llm_compiles(&self) {
        while self.has_in_flight_background_llm_compile() {
            let notified = self.background_llm_idle_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if !self.has_in_flight_background_llm_compile() {
                break;
            }
            notified.await;
        }
    }
}

pub(super) fn now_epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Extracts the outermost balanced JSON object slice `{ ... }` from raw LLM text,
/// tolerating markdown code fences (` ```json ... ``` `) and surrounding prose.
pub(super) fn extract_json_object_str(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }

    // Prefer stripping an outer fenced code block if present.
    let candidate = strip_markdown_json_fence(trimmed);
    find_balanced_json_object(candidate).or_else(|| find_balanced_json_object(trimmed))
}

fn strip_markdown_json_fence(input: &str) -> &str {
    let Some(after_open) = input.strip_prefix("```") else {
        return input;
    };
    let after_lang = match after_open.find('\n') {
        Some(nl) => &after_open[nl + 1..],
        None => after_open,
    };
    match after_lang.rfind("```") {
        Some(close) => after_lang[..close].trim(),
        None => after_lang.trim(),
    }
}

fn find_balanced_json_object(input: &str) -> Option<&str> {
    let start = input.find('{')?;
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;

    for (rel_idx, ch) in input[start..].char_indices() {
        if in_string {
            if escaped {
                escaped = false;
                continue;
            }
            match ch {
                '\\' => escaped = true,
                '"' => in_string = false,
                _ => {}
            }
            continue;
        }

        match ch {
            '"' => in_string = true,
            '{' => depth += 1,
            '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    let end = start + rel_idx + ch.len_utf8();
                    return input.get(start..end);
                }
            }
            _ => {}
        }
    }

    None
}
