//! Application service layer for the World Compiler (Plan A) architecture.
//!
//! Coordinates compile-on-write incremental IR construction (`offline_compiler`),
//! provider-agnostic LLM calls via Tavern's `ChatCompletionService` (`llm_client`),
//! and per-turn External World Environment retrieval, Planned Reconstruction,
//! and 1-hop RLM atomic verbatim closure (`planner`).

pub mod llm_client;
pub mod offline_compiler;
pub mod planner;

#[cfg(test)]
mod tests;

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use tracing::warn;

use crate::errors::ApplicationError;
use crate::services::embedding_service::{EmbeddingService, EmbeddingSourceContext};
use tt_ports::repositories::vector_repository::{LocalEmbeddingModel, VectorRepository};
use tt_ports::repositories::world_compiler_repository::WorldCompilerRepository;
use tt_ports::repositories::world_info_repository::WorldInfoRepository;

pub use llm_client::{
    ChatCompletionCompilerLlmClient, CompilerLlmRequest, CompilerLlmResponse,
    WorldCompilerLlmClient, sanitize_error_for_log, sanitize_text_for_log,
};
pub use offline_compiler::{CompileBooksOptions, CompileBooksReport};
pub use planner::{
    BriefTokenCount, PlannedWorldContextRequest, PlannedWorldContextResult, WorldCompilerTurnTrace,
    WorldEntryRuntimeEvaluator,
};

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
    next_generation: u64,
    slots: HashMap<(String, String), BackgroundVectorSyncSlot>,
}

impl BackgroundVectorSyncRegistry {
    fn allocate_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        if self.next_generation == 0 {
            self.next_generation = 1;
        }
        self.next_generation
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
    /// Tracks `(book_name, vector_scope_profile)` -> completeness metadata for books confirmed
    /// to have a 100% complete, zero-stale `wi_units:{book}` index.
    /// Cache hits verify the stored vector hash count against the vector repository, avoiding
    /// SQLite unit/body reads and embedding calls (not a strict O(1) storage scan).
    /// Cleared/invalidated on partial failure, IR mutation, purge, or dimension mismatch.
    unit_vector_sync_cache: Arc<Mutex<HashMap<(String, String), UnitVectorSyncCacheEntry>>>,
    /// Unified state machine tracking active non-blocking background unit-level vector sync tasks
    /// keyed by `(book_name, vector_scope_profile)`, generation ownership, and any follow-up
    /// `target_dimension` escalation queued while a task is in flight.
    background_vector_syncs: Arc<Mutex<BackgroundVectorSyncRegistry>>,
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
            unit_vector_sync_cache: Arc::new(Mutex::new(HashMap::new())),
            background_vector_syncs: Arc::new(Mutex::new(BackgroundVectorSyncRegistry::default())),
            active_foreground_queries: Arc::new(AtomicUsize::new(0)),
            foreground_idle_notify: Arc::new(tokio::sync::Notify::new()),
        }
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

    pub fn embedding_service(&self) -> Option<&Arc<EmbeddingService>> {
        self.embedding_service.as_ref()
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

    /// Enqueues deduplicated non-blocking background unit-level vector sync for the given
    /// `book_names` under `local_model` with active cross-book semantic scope `scope_books`.
    ///
    /// Returns the list of newly queued book names (books already in flight coalesce pending
    /// dimension escalations and scope changes cleanly without spawning duplicate tasks).
    /// Safe even if called outside a Tokio runtime (gracefully returns empty Vec with diagnostic
    /// when no handle exists).
    pub(super) fn schedule_background_unit_vector_sync(
        &self,
        book_names: &[String],
        scope_books: &[String],
        local_model: LocalEmbeddingModel,
        target_dimension: Option<usize>,
        diagnostics: &mut Vec<String>,
    ) -> Vec<String> {
        if self.vector_repository.is_none()
            || self.embedding_service.is_none()
            || book_names.is_empty()
        {
            return Vec::new();
        }

        let scope_profile = EmbeddingSourceContext::local_default(local_model)
            .scope("")
            .profile;
        let normalized_scope: BTreeSet<String> = scope_books
            .iter()
            .map(|b| b.trim())
            .filter(|b| !b.is_empty())
            .map(str::to_string)
            .collect();

        let mut seen_books = HashSet::<&str>::new();
        let mut newly_queued = Vec::<String>::new();
        let mut to_spawn = Vec::<(String, u64, Option<usize>, Vec<String>)>::new();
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
                let mut book_scope = normalized_scope.clone();
                book_scope.insert(book_name.to_string());

                let key = (book_name.to_string(), scope_profile.clone());
                if let Some(slot) = registry.slots.get_mut(&key) {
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
                for (book, _, current_dim, _) in &pending_work {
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
                for ((book, generation, _, run_scope_books), sync_clean) in
                    pending_work.iter().zip(sync_clean_flags)
                {
                    let key = (book.clone(), task_scope_profile.clone());
                    let has_pending_followup = {
                        let registry = service
                            .background_vector_syncs
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        registry.slots.get(&key).is_some_and(|slot| {
                            slot.generation == *generation
                                && (slot.pending_target_dimension.is_some() || slot.rerun_requested)
                        })
                    };
                    if !sync_clean || has_pending_followup {
                        continue;
                    }

                    // Follow `book`'s own authoritative persisted `scope_books` (written by
                    // foreground `compile_books` / Step 0) rather than forcing a potentially
                    // stale `run_scope_books` snapshot back onto the book.
                    service
                        .run_background_semantic_vector_linking_with_cas_retry(
                            book,
                            &[],
                            local_model,
                        )
                        .await;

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
                    if has_pending_followup_after_link {
                        continue;
                    }

                    let mut sibling_set = BTreeSet::<String>::new();
                    for scoped in run_scope_books {
                        let trimmed = scoped.trim();
                        if !trimmed.is_empty() && trimmed != book.as_str() {
                            sibling_set.insert(trimmed.to_string());
                        }
                    }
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

                    if !sibling_set.is_empty() {
                        let sibling_books: Vec<String> = sibling_set.into_iter().collect();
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
                                    // Sibling finalization only helps books whose OWN authoritative
                                    // persisted `scope_books` still includes `book` and whose
                                    // `vector_linked_model_profile` is still incomplete/deferred.
                                    // Never widen or revert a sibling's contracted scope using this
                                    // task's potentially stale `run_scope_books`.
                                    let sibling_still_references_book =
                                        state.scope_books.iter().any(|s| s == book);
                                    let profile_mismatch =
                                        state.vector_linked_model_profile != task_scope_profile;
                                    if sibling_still_references_book && profile_mismatch {
                                        service
                                            .run_background_semantic_vector_linking_with_cas_retry(
                                                &state.book_name,
                                                &[],
                                                local_model,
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
                let mut next_work = Vec::<(String, u64, Option<usize>, Vec<String>)>::new();
                {
                    let mut registry = service
                        .background_vector_syncs
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    for (book, generation, _, _) in pending_work {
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
                                    next_work.push((book, generation, next_dim, next_scope));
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
    ) {
        let cas_marker = format!("semantic_graph_background_cas_conflict[{book_name}]");
        let scope_profile = EmbeddingSourceContext::local_default(local_model)
            .scope("")
            .profile;
        for attempt in 0..2 {
            let mut link_diags = Vec::new();
            match self
                .complete_background_semantic_vector_linking_for_book(
                    book_name,
                    scope_books,
                    local_model,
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
