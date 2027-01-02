//! Per-turn External World Environment (E), Planned Reconstruction, dynamic EJS runtime
//! evaluation, and 1-hop RLM atomic verbatim closure producing a single budgeted `<scene_brief>`.

mod admission;
mod agent;
mod closure;
mod retrieval;
pub(crate) mod session_memory;
mod signals;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;

use crate::errors::ApplicationError;
use tt_domain::macro_engine::MacroEngine;
use tt_domain::models::settings::DEFAULT_WORLD_COMPILER_AGENT_MAX_TOTAL_TOKENS;
use tt_domain::models::world_info::compiler::{
    CompiledEntryRecord, CompiledUnit, EntryAudience, EntrySemanticRole, RenderedSceneBrief,
    WORLD_IR_VERSION, has_dynamic_ejs_logic,
};
use tt_domain::models::world_info::matcher::{GreenLightConfig, GreenLightScanContext};
use tt_domain::models::world_info::{WorldBookScope, WorldEntry};
use tt_ports::repositories::vector_repository::LocalEmbeddingModel;
use tt_ports::repositories::world_info_repository::WorldEntryHeader;

use super::WorldCompilerService;
use super::llm_client::{WorldCompilerLlmClient, sanitize_text_for_log};

#[cfg(test)]
pub(super) use signals::{
    TurnContinuityMode, build_query_signals, detect_turn_continuity_mode,
    strip_negated_dismissal_clauses,
};

#[cfg(test)]
pub(super) use retrieval::{AdaptiveSlateLimits, is_high_specificity_sensory_key};

use admission::{
    ConditionalAccess, DYNAMIC_EJS_RUNTIME_MARKER, MAX_ROUTER_LOOKUP_QUERIES, ReconstructionPlan,
    converge_and_render_scene_brief, enforce_plan_admission_invariants, is_candidate_admissible,
    plan_deterministically, prepare_step3_closure_state, push_to_canonical_slot,
};
use retrieval::{
    AgentHybridUnitHit, CandidateReason, EntryKey, IndexedRetrievalState,
    apply_ambiguous_only_router_guard, build_book_scope_by_name, effective_exclusive_group,
    evaluate_router_lookup_unit_candidate, hydrate_selected_entry_siblings_on_demand,
    is_pinned_turn_contract, merge_source_compact_text_if_enriched, ordered_unique_book_names,
    retrieve_and_score_candidates, search_hybrid_units_for_agent,
};
pub use session_memory::{
    PendingTurnMemoryCommit, TurnMemoryDiagnosticsSnapshot, TurnSessionContext,
};
use signals::QuerySignals;

const DEFAULT_ELASTIC_SAFETY_CEILING: usize = 6000;
const ELASTIC_CEILING_CONTEXT_RATIO_PCT: usize = 30;
const MAX_ROUTER_LOOKUP_ADDED_UNITS: usize = 6;
const ROUTER_LOOKUP_FTS_LIMIT: usize = 8;

/// Token count returned by `WorldEntryRuntimeEvaluator::count_final_brief_tokens` for the
/// assembled `<scene_brief>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BriefTokenCount {
    /// Exact count produced by the active generation model's real tokenizer.
    Exact(usize),
    /// Fallback estimate produced when the real tokenizer was unavailable; the planner logs an
    /// explicit diagnostic and enforces a conservative 15% safety margin on this estimate.
    EstimatedFallback(usize),
}

/// Runtime evaluator hook for WorldInfo entries containing dynamic EJS template logic,
/// transactional side-effect rollback, finalized unit post-processing, and real-tokenizer
/// brief budget verification.
#[async_trait]
pub trait WorldEntryRuntimeEvaluator: Send + Sync {
    /// Whether dynamic EJS execution is enabled. When `false` (e.g. `evaluate_ejs == false`),
    /// the planner strictly blocks dynamic EJS entries instead of passing through raw `<% ... %>`,
    /// while still running `finalize_unit_text` and `count_final_brief_tokens` on static units.
    fn supports_dynamic_ejs(&self) -> bool {
        true
    }

    fn begin_transaction(&self) -> usize {
        0
    }

    fn rollback_transaction(&self, _checkpoint_id: usize) {}

    /// Evaluates dynamic EJS for a single raw `WorldEntry` ONLY (no WorldInfo Regex here).
    async fn evaluate_entry(&self, entry: &WorldEntry) -> Result<String, ApplicationError>;

    /// Applies macro expansion (when `!already_macro_expanded`) and a SINGLE
    /// `RegexPlacement::WorldInfo` pass on one finalized unit body BEFORE `<scene_brief>` XML wrapping.
    async fn finalize_unit_text(
        &self,
        text: &str,
        _already_macro_expanded: bool,
    ) -> Result<String, ApplicationError> {
        Ok(text.to_string())
    }

    /// Returns real tokenizer token count for the assembled `<scene_brief>`, an explicit
    /// `EstimatedFallback` when the real tokenizer is unavailable, or `None` to fall back
    /// directly to `estimate_tokens_fast` (offline unit tests / eval harnesses).
    async fn count_final_brief_tokens(&self, _rendered_brief: &str) -> Option<BriefTokenCount> {
        None
    }
}

/// Input contract for `WorldCompilerService::plan_world_context`.
#[derive(Debug, Clone)]
pub struct PlannedWorldContextRequest {
    pub scoped_books: Vec<(WorldBookScope, String)>,
    pub chat_history: Vec<(String, String)>,
    pub user_input: String,
    pub active_anchors: Vec<String>,
    pub token_budget: usize,
    pub explicit_token_budget: Option<usize>,
    pub available_context_tokens: Option<usize>,
    pub use_llm_reconstructor: bool,
    pub enable_atomic_closure: bool,
    pub forced_refs: HashSet<(String, String)>,
    /// Canonical entry references (`"worldinfo:<book>#<uid>"`) already executed & injected by
    /// another prompt stage (e.g. enabled `[GENERATE:BEFORE]` / `[GENERATE:AFTER]` shortcuts)
    /// that `WorldCompilerService` must exclude from planning, dynamic EJS evaluation, and
    /// `<scene_brief>` synthesis to guarantee single execution and zero duplication.
    pub excluded_entry_refs: HashSet<String>,
    pub green_light_config: Option<GreenLightConfig>,
    pub scan_context: Option<GreenLightScanContext>,
    pub macro_engine: Option<MacroEngine>,
    pub pre_evaluated_entries: HashMap<(String, i64), String>,
    pub preloaded_headers: Option<Arc<Vec<WorldEntryHeader>>>,
    /// Local embedding model used for unit-level vector sync & online dense recall.
    pub local_embedding_model: LocalEmbeddingModel,
    /// Whether to automatically incrementally index compiled units into `wi_units:{book}`.
    pub auto_vector_index_enabled: bool,
    /// When `true` (default for offline/test callers), missing or mismatched unit vectors are
    /// synced inline during planning for determinism. Live chat (`ContextCompilerService`) sets
    /// `false` so missing/stale unit vectors are enqueued onto a deduplicated non-blocking
    /// background task instead of stalling chat TTFT.
    pub sync_unit_vectors_inline: bool,
    /// Initial per-book vector Top-K before stepped post-filter expansion (`8..=128`).
    pub vector_top_k: usize,
    /// Minimum cosine similarity threshold for vector recall (`0.10..=0.90`).
    pub vector_min_score: f32,
    /// Whether `compiler_llm` mode may run the adaptive multi-step read-only Retrieval Agent.
    pub adaptive_retrieval_agent_enabled: bool,
    /// Maximum read-only Retrieval Agent steps (`1..=4`, default `3` = up to 2 explore + 1 finish).
    pub agent_max_steps: usize,
    /// Hard cumulative `prompt_tokens + completion_tokens` budget for the Retrieval Agent
    /// across steps (minimum `2_000`, default `32_000`).
    pub agent_max_total_tokens: usize,
    /// Hard wall-clock timeout budget for the Retrieval Agent loop in milliseconds
    /// (`2_000..=60_000`, default `12_000`).
    pub agent_timeout_ms: u64,
    /// Whether background offline LLM semantic compilation may be scheduled for mounted books
    /// containing eligible heuristic-compiled entries (`token_count > 220`).
    pub offline_llm_compile_enabled: bool,
    /// Optional live persisted chat session identity enabling bounded in-memory cross-turn prefix
    /// reuse and non-binding incremental scene memory strictly for eligible `CompilerLlm` adaptive
    /// chat turns. Always `None` for previews, inline chats, rewinds, rerolls, and local runs.
    pub session_context: Option<TurnSessionContext>,
    /// When `true`, `plan_world_context_with_evaluator` returns `pending_turn_memory` on
    /// [`PlannedWorldContextResult`] without committing it immediately so outer budget enforcement
    /// (e.g. `ContextCompilerService`) commits ONLY if `<scene_brief>` is not reclaimed.
    pub defer_session_memory_commit: bool,
    /// Optional monotonic turn-ordering ticket pre-allocated synchronously at the outer
    /// compilation entry BEFORE any async I/O, retrieval, or `route_identity().await`. When
    /// omitted on a direct `plan_world_context` call with `session_context.is_some()`, a ticket
    /// is allocated synchronously at planner entry prior to the first `.await`.
    pub turn_memory_ticket: Option<u64>,
}

impl Default for PlannedWorldContextRequest {
    fn default() -> Self {
        Self {
            scoped_books: Vec::new(),
            chat_history: Vec::new(),
            user_input: String::new(),
            active_anchors: Vec::new(),
            token_budget: 0,
            explicit_token_budget: None,
            available_context_tokens: None,
            use_llm_reconstructor: false,
            enable_atomic_closure: true,
            forced_refs: HashSet::new(),
            excluded_entry_refs: HashSet::new(),
            green_light_config: None,
            scan_context: None,
            macro_engine: None,
            pre_evaluated_entries: HashMap::new(),
            preloaded_headers: None,
            local_embedding_model: LocalEmbeddingModel::default(),
            auto_vector_index_enabled: true,
            sync_unit_vectors_inline: true,
            vector_top_k: 32,
            vector_min_score: 0.35,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            agent_max_total_tokens: DEFAULT_WORLD_COMPILER_AGENT_MAX_TOTAL_TOKENS as usize,
            agent_timeout_ms: 12_000,
            offline_llm_compile_enabled: false,
            session_context: None,
            defer_session_memory_commit: false,
            turn_memory_ticket: None,
        }
    }
}

/// Complete audit and observability trace for a single planned WorldInfo turn.
#[derive(Debug, Clone, Default)]
pub struct WorldCompilerTurnTrace {
    pub total_source_entries: usize,
    pub filtered_background_only_count: usize,
    pub filtered_system_only_count: usize,
    pub blocked_guarded_predicates: Vec<String>,
    pub ambiguous_quarantined_refs: Vec<String>,
    pub rejected_false_positives: Vec<(String, String)>,
    pub candidate_unit_count: usize,
    pub ppr_promoted_units: Vec<String>,
    pub verbatim_spans_fetched: Vec<String>,
    pub brief_tokens: usize,
    pub effective_token_ceiling: usize,
    pub degraded_to_compact_count: usize,
    pub degraded_to_pointer_count: usize,
    pub reconstructor_prompt_tokens: usize,
    pub reconstructor_completion_tokens: usize,
    pub agent_steps_used: usize,
    pub agent_tool_calls: usize,
    pub agent_units_discovered: usize,
    pub agent_skipped_sufficient: bool,
    pub agent_skip_reason: Option<String>,
    pub agent_zero_hit_rescue: bool,
    pub agent_budget_capped: bool,
    pub unit_vector_hits_count: usize,
    pub dependency_closure_hops: usize,
    pub dependency_closure_entries_added: usize,
    pub dependency_closure_suppressed_edges: usize,
    pub uncertain_dependency_edges_count: usize,
    pub conditional_edges_evaluated: usize,
    pub conditional_edges_satisfied: usize,
    pub conditional_edges_unsatisfied: usize,
    pub conditional_edges_unknown: usize,
    pub background_vector_sync_queued: Vec<String>,
    pub background_llm_compile_queued: Vec<String>,
    pub turn_memory_hit: bool,
    pub turn_memory_reused_units: usize,
    pub turn_memory_changed_units: usize,
    pub turn_memory_scene_hint_units: usize,
    pub turn_memory_common_prefix_chars: usize,
    pub local_stage_ms: u64,
    pub llm_stage_ms: u64,
    pub diagnostics: Vec<String>,
}

/// Synthesized `<scene_brief>`, its matching turn trace, and deduplicated admitted entry keys.
#[derive(Debug, Clone)]
pub struct PlannedWorldContextResult {
    pub brief: RenderedSceneBrief,
    pub trace: WorldCompilerTurnTrace,
    pub admitted_entry_keys: Vec<(String, i64)>,
    pub pending_turn_memory: Option<PendingTurnMemoryCommit>,
}

fn empty_planned_result(trace: WorldCompilerTurnTrace) -> PlannedWorldContextResult {
    PlannedWorldContextResult {
        brief: RenderedSceneBrief {
            text: String::new(),
            estimated_tokens: 0,
            included_unit_ids: Vec::new(),
            dropped_unit_ids: Vec::new(),
            degraded_to_compact_ids: Vec::new(),
            degraded_to_pointer_ids: Vec::new(),
        },
        trace,
        admitted_entry_keys: Vec::new(),
        pending_turn_memory: None,
    }
}

impl WorldCompilerService {
    /// Plans and synthesizes a budgeted `<scene_brief>` for the active turn without a live
    /// dynamic EJS runtime evaluator (unevaluated dynamic EJS units are strictly guarded).
    pub async fn plan_world_context(
        &self,
        req: &PlannedWorldContextRequest,
        llm: Option<&dyn WorldCompilerLlmClient>,
    ) -> Result<PlannedWorldContextResult, ApplicationError> {
        self.plan_world_context_with_evaluator(req, llm, None).await
    }

    /// Plans and synthesizes a budgeted `<scene_brief>` for the active turn using:
    /// - Step 0: O(B) header + manifest + IR summary warm freshness check (zero full-table scans)
    /// - Step 1: Index-first candidate hydration, native SillyTavern activation guards &
    ///   `/regex/flags` + `selective` secondary keys, CJK/ASCII semantic scoring, multi-facet
    ///   convergence, local indexed PPR, and candidate slate assembly
    /// - Step 2: Planned Reconstruction (LLM Reconstructor or deterministic local planner) +
    ///   canonical slot routing, atomic mechanics closure, and cross-slot exclusivity
    /// - Step 3: Dynamic EJS runtime evaluation (or non-contradictory drop/guard), 1-hop RLM
    ///   atomic verbatim closure via `get_entries_by_keys`, and hard-budgeted `<scene_brief>`.
    pub async fn plan_world_context_with_evaluator(
        &self,
        req: &PlannedWorldContextRequest,
        llm: Option<&dyn WorldCompilerLlmClient>,
        runtime_evaluator: Option<&dyn WorldEntryRuntimeEvaluator>,
    ) -> Result<PlannedWorldContextResult, ApplicationError> {
        // Allocate (or adopt an outer-entry) strictly monotonic turn-ordering ticket synchronously
        // BEFORE ANY `.await` (retrieval, DB reads, or `route_identity().await`) so an earlier
        // request that stalls in async I/O can never receive a larger `start_seq` than a newer
        // turn and overwrite it.
        let early_turn_memory_ticket = if req.session_context.is_some() {
            Some(
                req.turn_memory_ticket
                    .filter(|&ticket| ticket > 0)
                    .unwrap_or_else(|| self.allocate_turn_memory_ticket()),
            )
        } else {
            None
        };

        let budget = resolve_effective_token_budget(
            req.explicit_token_budget,
            req.token_budget,
            req.available_context_tokens,
        );
        let mut trace = WorldCompilerTurnTrace {
            effective_token_ceiling: budget,
            ..Default::default()
        };

        if budget == 0 {
            return Ok(empty_planned_result(trace));
        }

        let book_names = ordered_unique_book_names(&req.scoped_books);
        if book_names.is_empty() {
            return Ok(empty_planned_result(trace));
        }
        let book_scope_by_name = build_book_scope_by_name(&req.scoped_books);

        let local_start = Instant::now();
        let query_signals = signals::build_query_signals(req);
        let has_runtime_agent = req.use_llm_reconstructor && llm.is_some();

        // Step 0 + Step 1: O(B) warm freshness + TRUE on-demand indexed retrieval & scoring.
        let Some(mut state) = retrieve_and_score_candidates(
            self,
            req,
            &book_names,
            &book_scope_by_name,
            &query_signals,
            budget,
            has_runtime_agent,
            &mut trace,
        )
        .await?
        else {
            trace.local_stage_ms = local_start.elapsed().as_millis() as u64;
            return Ok(empty_planned_result(trace));
        };
        trace.local_stage_ms = local_start.elapsed().as_millis() as u64;

        struct PreparedTurnMemoryMeta {
            session_key: String,
            start_seq: u64,
            turn_len: usize,
            turn_end_digest: String,
            corpus_fingerprint: String,
        }

        let mut prepared_turn_memory_meta: Option<PreparedTurnMemoryMeta> = None;
        let mut agent_rendered_prefix: Option<session_memory::RenderedPrefixSnapshot> = None;

        // Step 2: Planned Reconstruction (Adaptive Multi-Step Retrieval Agent / 1-pass LLM
        // Reconstructor, or deterministic local planner).
        let mut plan = if req.use_llm_reconstructor
            && let Some(client) = llm
        {
            let llm_start = Instant::now();
            let timeout_budget = agent::resolve_agent_timeout_budget(req);
            let agent_deadline = tokio::time::Instant::now() + timeout_budget;

            let multi_step = req.adaptive_retrieval_agent_enabled && req.agent_max_steps > 1;
            let turn_memory_lookup =
                if multi_step && let Some(session_ctx) = req.session_context.as_ref() {
                    let start_seq = early_turn_memory_ticket
                        .unwrap_or_else(|| self.allocate_turn_memory_ticket());
                    let route_identity = client.route_identity().await;
                    let session_key = session_memory::compute_session_key(
                        session_ctx,
                        &req.scoped_books,
                        &route_identity,
                    );
                    let corpus_fingerprint = session_memory::compute_corpus_fingerprint(
                        &req.scoped_books,
                        &state.manifests,
                        &state.live_headers,
                    );
                    let history_digests = session_memory::compute_turn_history_digests(
                        &req.chat_history,
                        &req.user_input,
                    );
                    let lookup = {
                        let mut store = self
                            .turn_memory_store()
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        store.lookup_for_turn(
                            &session_key,
                            start_seq,
                            &history_digests,
                            &corpus_fingerprint,
                            query_signals.turn_mode,
                        )
                    };
                    prepared_turn_memory_meta = Some(PreparedTurnMemoryMeta {
                        session_key,
                        start_seq,
                        turn_len: history_digests.turn_len,
                        turn_end_digest: history_digests.turn_end_digest,
                        corpus_fingerprint,
                    });
                    Some(lookup)
                } else {
                    None
                };

            if multi_step {
                match tokio::time::timeout_at(
                    agent_deadline,
                    agent::prepare_turn_offers(
                        self,
                        &mut state,
                        &query_signals,
                        turn_memory_lookup.as_ref(),
                    ),
                )
                .await
                {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => trace.diagnostics.push(format!(
                        "planner turn_offers_error: {}",
                        super::llm_client::sanitize_error_for_log(&err)
                    )),
                    Err(_) => trace.diagnostics.push("planner turn_offers_timeout".into()),
                }
            }
            let should_invoke_llm = if req.adaptive_retrieval_agent_enabled {
                match agent::evaluate_local_sufficiency_gate(
                    req,
                    &state,
                    &book_scope_by_name,
                    &query_signals,
                    budget,
                    &trace,
                ) {
                    agent::LocalSufficiencyDecision::Sufficient(reason) => {
                        trace.agent_skipped_sufficient = true;
                        trace.agent_skip_reason = Some(reason.to_string());
                        trace.agent_steps_used = 0;
                        trace.agent_tool_calls = 0;
                        false
                    }
                    agent::LocalSufficiencyDecision::ZeroHitRescue => {
                        trace.agent_zero_hit_rescue = true;
                        true
                    }
                    agent::LocalSufficiencyDecision::InvokeAgent => true,
                    agent::LocalSufficiencyDecision::SkipNoCandidates => false,
                }
            } else {
                !state.uncertain_dependency_hints.is_empty()
                    || state.candidate_slate.iter().any(|eval| {
                        !is_pinned_turn_contract(
                            &eval.unit,
                            eval.source_constant,
                            eval.entry_total_tokens,
                            &book_scope_by_name,
                        )
                    })
            };

            if should_invoke_llm {
                let outcome = agent::run_adaptive_retrieval_agent(
                    self,
                    req,
                    client,
                    &mut state,
                    &book_names,
                    &book_scope_by_name,
                    &query_signals,
                    budget,
                    agent_deadline,
                    turn_memory_lookup.as_ref(),
                    &mut trace,
                )
                .await;

                let mut resolved_plan = match outcome {
                    Some(mut exec) => {
                        agent_rendered_prefix = exec.rendered_prefix;
                        // Single-pass and adaptive plans share the same gate before any lookup.
                        exec.plan.restrict_pending_conditions(&state);
                        exec.plan
                    }
                    None => {
                        let mut fallback = plan_deterministically(
                            &state.candidate_slate,
                            &state.focused_sensory_books,
                        );
                        fallback.restrict_pending_conditions(&state);
                        fallback
                    }
                };

                // Bounded 1-hop hybrid (FTS + unit-vector) lookup requested by Finish / Reconstructor
                // shares the EXACT same absolute end-to-end deadline and `llm_stage_ms` accounting.
                if !resolved_plan.lookup_queries.is_empty() {
                    match tokio::time::timeout_at(
                        agent_deadline,
                        execute_router_one_hop_lookups(
                            self,
                            req,
                            &mut resolved_plan,
                            &mut state,
                            &book_names,
                            &book_scope_by_name,
                            &query_signals,
                            &mut trace,
                        ),
                    )
                    .await
                    {
                        Ok(res) => res?,
                        Err(_) => {
                            trace.agent_budget_capped = true;
                            trace.agent_skip_reason = Some("agent_timeout".to_string());
                            trace.diagnostics.push(format!(
                                "planner router_1hop_lookup_timeout (budget_ms={}); preserving validated plan selections",
                                timeout_budget.as_millis()
                            ));
                        }
                    }
                }

                trace.llm_stage_ms = llm_start.elapsed().as_millis() as u64;
                resolved_plan
            } else {
                plan_deterministically(&state.candidate_slate, &state.focused_sensory_books)
            }
        } else {
            plan_deterministically(&state.candidate_slate, &state.focused_sensory_books)
        };

        // Non-LLM deterministic plans never populate `lookup_queries`, but keep this defensive
        // hook for any future local caller while LLM plans already ran under `agent_deadline`.
        if !plan.lookup_queries.is_empty() && trace.agent_steps_used == 0 {
            execute_router_one_hop_lookups(
                self,
                req,
                &mut plan,
                &mut state,
                &book_names,
                &book_scope_by_name,
                &query_signals,
                &mut trace,
            )
            .await?;
        }

        // On-demand sibling & same-book sensory charter hydration for selected entries.
        hydrate_selected_entry_siblings_on_demand(self, &plan, &mut state, &query_signals).await?;

        // Unified Rust admission gate across BOTH LLM and local planner paths.
        let (explicitly_selected_ids, auto_co_paired_core_ids) = enforce_plan_admission_invariants(
            &mut plan,
            &state.candidates_by_id,
            &state.unit_ids_by_entry,
            &state.exclusivity_index,
            &book_scope_by_name,
            &state.focused_sensory_books,
            budget,
            &mut trace.diagnostics,
        );

        // Step 3A: Batch `get_entries_by_keys` ONCE outside the replay convergence loop,
        // whole-entry dynamic EJS gating/collapsing, and budget-driven full-first LoD-0 hydration.
        let mut prepared = prepare_step3_closure_state(
            self,
            req,
            &mut plan,
            &state.candidates_by_id,
            &state.unit_ids_by_entry,
            &state.exclusivity_index,
            &book_scope_by_name,
            &explicitly_selected_ids,
            &auto_co_paired_core_ids,
            &query_signals,
            &state.focused_sensory_books,
            budget,
            runtime_evaluator,
            &mut trace,
        )
        .await?;

        trace
            .rejected_false_positives
            .extend(std::mem::take(&mut plan.rejected_false_positives));

        // Step 3B: Monotonic-shrinking, checkpointed deterministic replay convergence loop
        // enforcing zero leaked dynamic EJS side effects, single-pass unit macro/WorldInfo regex
        // finalization before XML wrapping, and real-tokenizer hard budget compliance.
        let (brief, admitted_entry_keys) = converge_and_render_scene_brief(
            &mut plan,
            &mut prepared,
            &query_signals.active_user_text,
            &state.candidates_by_id,
            &state.unit_ids_by_entry,
            &explicitly_selected_ids,
            budget,
            runtime_evaluator,
            &mut trace,
        )
        .await?;

        // Build cross-turn snapshot ONLY when an eligible adaptive Agent succeeded AND rendered a
        // valid final brief; record ONLY non-dynamic, non-pinned unit IDs truly included in
        // `brief.included_unit_ids` (never caching dynamic EJS text or condition decisions).
        let mut pending_turn_memory = None;
        if let (Some(meta), Some(rendered_prefix)) =
            (prepared_turn_memory_meta, agent_rendered_prefix)
        {
            let mut active_static_units = Vec::new();
            let mut seen_active = HashSet::<String>::new();
            for unit_id in &brief.included_unit_ids {
                if !seen_active.insert(unit_id.clone()) {
                    continue;
                }
                let Some(cand) = state.candidates_by_id.get(unit_id) else {
                    continue;
                };
                let is_dynamic = cand.entry.requires_runtime_eval
                    || cand.unit.requires_runtime_eval
                    || cand.unit.compact_text.contains(DYNAMIC_EJS_RUNTIME_MARKER)
                    || has_dynamic_ejs_logic(&cand.unit.compact_text);
                // A condition was adjudicated for this turn only, never for its successor.
                if is_dynamic
                    || plan
                        .conditional_access
                        .contains_key(&(cand.unit.book_name.clone(), cand.unit.uid))
                    || plan.conditional_access_for(cand) != ConditionalAccess::Active
                    || is_pinned_turn_contract(
                        &cand.unit,
                        cand.source_constant,
                        cand.entry_total_tokens,
                        &book_scope_by_name,
                    )
                {
                    continue;
                }
                // A borrowed source gets one turn. Re-selecting it alone cannot mint a new
                // lease, even if the Agent read a different section of the same entry.
                let borrowed = state.turn_offers.iter().any(|(source, offered)| {
                    *source == agent::OfferSource::Carryover
                        && offered.unit.book_name == cand.unit.book_name
                        && offered.unit.uid == cand.unit.uid
                });
                let current_key = !cand.matched_current_user_keys.is_empty();
                if borrowed
                    && !current_key
                    && !cand.source_mandatory_active
                    && !cand.source_contract_referenced
                {
                    continue;
                }
                active_static_units.push(session_memory::ActiveStaticUnit {
                    entry: (cand.unit.book_name.clone(), cand.unit.uid),
                    unit_id: unit_id.clone(),
                    priority: 4 * usize::from(current_key)
                        + 2 * usize::from(cand.unit.facet == "core")
                        + usize::from(cand.has_anchor_overlap),
                });
            }

            let pending = session_memory::build_pending_turn_memory_commit(
                meta.session_key,
                meta.start_seq,
                meta.turn_len,
                meta.turn_end_digest,
                meta.corpus_fingerprint,
                rendered_prefix,
                active_static_units,
            );
            if req.defer_session_memory_commit {
                pending_turn_memory = Some(pending);
            } else {
                self.commit_turn_memory(pending);
            }
        }

        Ok(PlannedWorldContextResult {
            brief,
            trace,
            admitted_entry_keys,
            pending_turn_memory,
        })
    }
}

/// Resolves the strict effective token ceiling for `<scene_brief>`, never exceeding
/// `available_context_tokens` when specified (including explicit `Some(0)` caps).
pub(super) fn resolve_effective_token_budget(
    explicit_token_budget: Option<usize>,
    legacy_token_budget: usize,
    available_context_tokens: Option<usize>,
) -> usize {
    if available_context_tokens == Some(0) {
        return 0;
    }
    if let Some(cap) = explicit_token_budget {
        return available_context_tokens.map_or(cap, |avail| cap.min(avail));
    }
    if legacy_token_budget > 0 {
        return available_context_tokens
            .map_or(legacy_token_budget, |avail| legacy_token_budget.min(avail));
    }
    if let Some(avail) = available_context_tokens {
        if avail == 0 {
            0
        } else {
            (avail.saturating_mul(ELASTIC_CEILING_CONTEXT_RATIO_PCT) / 100)
                .max(1)
                .min(avail)
        }
    } else {
        DEFAULT_ELASTIC_SAFETY_CEILING
    }
}

fn is_valid_lookup_entry_record(rec: &CompiledEntryRecord, header: &WorldEntryHeader) -> bool {
    rec.audience == EntryAudience::Foreground
        && rec.role_kind != EntrySemanticRole::AssetComponent
        && rec.guarded_external_predicate.is_none()
        && rec.ir_version == WORLD_IR_VERSION
        && (header.content_sha256.is_empty() || rec.content_sha256 == header.content_sha256)
}

/// Executes bounded 1-hop local hybrid (FTS + unit-vector) lookups requested by the Router
/// Reconstructor without making any recursive LLM calls and while strictly respecting all native
/// activation gates, foreground/IR-version invariants, explicit rejections, and mutual exclusivity
/// groups.
#[allow(clippy::too_many_arguments)]
async fn execute_router_one_hop_lookups(
    service: &WorldCompilerService,
    req: &PlannedWorldContextRequest,
    plan: &mut ReconstructionPlan,
    state: &mut IndexedRetrievalState,
    book_names: &[String],
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    query_signals: &QuerySignals,
    trace: &mut WorldCompilerTurnTrace,
) -> Result<(), ApplicationError> {
    let queries: Vec<String> = plan
        .lookup_queries
        .iter()
        .take(MAX_ROUTER_LOOKUP_QUERIES)
        .cloned()
        .collect();
    if queries.is_empty() {
        return Ok(());
    }

    let mut selected_unit_ids: HashSet<String> = plan
        .selected_world_facts
        .iter()
        .chain(plan.selected_characters.iter())
        .chain(plan.selected_skills.iter())
        .chain(plan.selected_references.iter())
        .cloned()
        .collect();

    let mut claimed_groups = HashMap::<String, EntryKey>::new();
    for uid in &selected_unit_ids {
        let Some(cand) = state.candidates_by_id.get(uid) else {
            continue;
        };
        let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
        if !cand.unit.exclusive_group.is_empty() {
            claimed_groups
                .entry(cand.unit.exclusive_group.clone())
                .or_insert_with(|| entry_key.clone());
        }
        if let Some(auth_groups) = state.exclusivity_index.entry_groups.get(&entry_key) {
            for group in auth_groups {
                claimed_groups
                    .entry(group.clone())
                    .or_insert_with(|| entry_key.clone());
            }
        }
    }

    let raw_hits = search_hybrid_units_for_agent(
        service,
        &queries,
        book_names,
        book_scope_by_name,
        state,
        req.local_embedding_model,
        req.vector_top_k,
        req.vector_min_score,
        ROUTER_LOOKUP_FTS_LIMIT,
        &mut trace.diagnostics,
    )
    .await;

    let mut candidate_hits = Vec::<AgentHybridUnitHit>::new();
    let mut seen_hit_ids = HashSet::<String>::new();
    let mut missing_entry_keys = Vec::<EntryKey>::new();
    let mut seen_missing_keys = HashSet::<EntryKey>::new();

    for hit in raw_hits {
        let unit = &hit.unit;
        if !book_scope_by_name.contains_key(&unit.book_name) {
            continue;
        }
        if selected_unit_ids.contains(&unit.unit_id)
            || plan.reconstructor_rejected_ids.contains(&unit.unit_id)
            || !seen_hit_ids.insert(unit.unit_id.clone())
        {
            continue;
        }
        let entry_key = (unit.book_name.clone(), unit.uid);
        if state.ineligible_entries.contains(&entry_key) {
            continue;
        }
        let Some(header) = state.header_by_key.get(&entry_key) else {
            continue;
        };
        if !header.content_sha256.is_empty() && unit.content_sha256 != header.content_sha256 {
            continue;
        }
        if !state.fg_entries.contains_key(&entry_key) && seen_missing_keys.insert(entry_key.clone())
        {
            missing_entry_keys.push(entry_key);
        }
        candidate_hits.push(hit);
    }

    if !missing_entry_keys.is_empty() {
        let fetched_entries = service
            .world_compiler_repository()
            .list_compiled_entries_for_keys(&missing_entry_keys)
            .await?;
        for rec in fetched_entries {
            let entry_key = (rec.book_name.clone(), rec.uid);
            if state.ineligible_entries.contains(&entry_key) {
                continue;
            }
            let Some(header) = state.header_by_key.get(&entry_key) else {
                continue;
            };
            if is_valid_lookup_entry_record(&rec, header) {
                state.fg_entries.insert(entry_key, rec);
            }
        }
    }

    if !candidate_hits.is_empty() {
        let units_for_index: Vec<CompiledUnit> =
            candidate_hits.iter().map(|h| h.unit.clone()).collect();
        state
            .exclusivity_index
            .ingest_units(&units_for_index, &state.header_by_key);
    }

    let mut added_units = 0usize;
    for hit in candidate_hits {
        if added_units >= MAX_ROUTER_LOOKUP_ADDED_UNITS {
            break;
        }
        let unit = hit.unit.clone();
        if selected_unit_ids.contains(&unit.unit_id)
            || plan.reconstructor_rejected_ids.contains(&unit.unit_id)
        {
            continue;
        }
        let entry_key = (unit.book_name.clone(), unit.uid);
        if state.ineligible_entries.contains(&entry_key) {
            continue;
        }
        let Some(header) = state.header_by_key.get(&entry_key).cloned() else {
            continue;
        };
        let Some(entry_rec) = state.fg_entries.get(&entry_key).cloned() else {
            continue;
        };
        if !is_valid_lookup_entry_record(&entry_rec, &header)
            || unit.content_sha256 != entry_rec.content_sha256
        {
            continue;
        }

        let mut unit_groups = Vec::<String>::new();
        let group = effective_exclusive_group(&unit, Some(&header));
        if !group.is_empty() {
            unit_groups.push(group.to_string());
        }
        if let Some(auth_groups) = state.exclusivity_index.entry_groups.get(&entry_key) {
            for group in auth_groups {
                if !unit_groups.contains(group) {
                    unit_groups.push(group.clone());
                }
            }
        }
        let has_exclusivity_conflict = unit_groups.iter().any(|group| {
            claimed_groups
                .get(group)
                .is_some_and(|winner| state.exclusivity_index.conflicts(group, winner, &entry_key))
        });
        if has_exclusivity_conflict {
            continue;
        }

        let hit_score = agent::normalize_agent_hit_score(&hit);

        let unit_id = unit.unit_id.clone();
        let mut eval = if let Some(existing) = state.candidates_by_id.get(&unit_id) {
            let mut existing = existing.clone();
            if hit.has_source_window {
                merge_source_compact_text_if_enriched(&mut existing.unit, &unit);
            }
            apply_ambiguous_only_router_guard(&mut existing, &header, state);
            existing
        } else {
            evaluate_router_lookup_unit_candidate(&unit, &entry_rec, &header, state, query_signals)
        };
        let access = plan.conditional_access_for(&eval);
        if access == ConditionalAccess::Blocked {
            trace
                .diagnostics
                .push(format!("planner router_1hop_condition_blocked: {unit_id}"));
            continue;
        }
        if let Err((_, diag_tag)) = is_candidate_admissible(&eval, &state.focused_sensory_books) {
            trace.diagnostics.push(format!(
                "planner router_1hop_inadmissible_rejected: {unit_id} ({diag_tag})"
            ));
            continue;
        }
        eval.score = eval.score.max(hit_score);
        eval.lexical_evidence = eval.lexical_evidence.max(hit_score);
        if hit.via_fts {
            eval.push_reason(CandidateReason::LexicalFts);
        }
        if hit.via_vector {
            eval.push_reason(CandidateReason::VectorSemantic);
        }
        let entry_total_tokens = eval.entry_total_tokens;
        push_to_canonical_slot(plan, &eval);
        if state
            .candidates_by_id
            .insert(unit_id.clone(), eval)
            .is_none()
        {
            let entry_units = state
                .unit_ids_by_entry
                .entry(entry_key.clone())
                .or_default();
            if !entry_units.contains(&unit_id) {
                entry_units.push(unit_id.clone());
                let cands = &state.candidates_by_id;
                entry_units.sort_by(|a, b| {
                    let a_start = cands.get(a).map_or(usize::MAX, |c| c.unit.byte_start);
                    let b_start = cands.get(b).map_or(usize::MAX, |c| c.unit.byte_start);
                    a_start.cmp(&b_start).then_with(|| a.cmp(b))
                });
            }
            state
                .entry_total_tokens_by_key
                .entry(entry_key.clone())
                .and_modify(|total| *total = (*total).max(entry_total_tokens))
                .or_insert(entry_total_tokens);
        }

        if access == ConditionalAccess::ReferenceOnly {
            trace
                .diagnostics
                .push(format!("planner router_1hop_reference_only: {unit_id}"));
        } else if !plan.need_verbatim_spans.contains(&unit_id) {
            plan.need_verbatim_spans.push(unit_id.clone());
        }
        selected_unit_ids.insert(unit_id);
        for group in unit_groups {
            claimed_groups
                .entry(group)
                .or_insert_with(|| entry_key.clone());
        }
        added_units += 1;
    }

    let logged_queries: Vec<String> = queries.iter().map(|q| sanitize_text_for_log(q)).collect();
    trace.diagnostics.push(format!(
        "router_1hop_lookup: queries=[{}] added_units={added_units}",
        logged_queries.join(", ")
    ));
    Ok(())
}

#[cfg(test)]
pub(super) mod router_lookup_tests {
    use std::collections::{HashMap, HashSet};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use tokio::sync::Mutex;

    use super::admission::{build_reconstructor_llm_request, parse_reconstructor_plan};
    use super::retrieval::{CandidateEval, NativeActivationContext};
    use super::*;
    use crate::services::world_compiler_service::llm_client::{
        CompilerLlmRequest, CompilerLlmResponse,
    };
    use crate::services::world_compiler_service::offline_compiler::CompileBooksOptions;
    use tt_contracts::byte_commit::CommitBegin;
    use tt_contracts::world_info::WorldInfoListItem;
    use tt_domain::errors::DomainError;
    use tt_domain::models::world_info::compiler::{
        CompiledBookManifest, CompiledEntryBundle, CompiledEntryRecord, CompiledTriple,
        CompiledUnit, CompilerSourceMode, EntryAudience, EntrySemanticRole,
        MAX_CACHED_SCOPE_VIEWS_PER_BOOK, UnitKind, WORLD_IR_VERSION, compute_scope_hash,
    };
    use tt_domain::models::world_info::distill::{
        estimate_tokens_fast, refresh_entry_derived_fields,
    };
    use tt_domain::models::world_info::{SelectiveLogic, WorldBookMeta, WorldEntryL1Source};
    use tt_ports::repositories::world_compiler_repository::{
        BookManifestUpdate, CompiledUnitFtsHit, ScopedSemanticGraphCas, WorldCompilerRepository,
    };
    use tt_ports::repositories::world_info_repository::{
        WorldBookReplaceMode, WorldEntryFtsHit, WorldInfoRepository,
    };

    #[derive(Default)]
    pub(super) struct StubWorldInfoRepo {
        books: Mutex<HashMap<String, (WorldBookMeta, Vec<WorldEntry>)>>,
    }

    impl StubWorldInfoRepo {
        pub(super) async fn put_book(
            &self,
            book_name: &str,
            revision: i64,
            entries: Vec<WorldEntry>,
        ) {
            let meta = WorldBookMeta {
                name: book_name.to_string(),
                display_name: book_name.to_string(),
                book_meta_raw: "{}".to_string(),
                entry_key_order: entries.iter().map(|e| e.entry_key.clone()).collect(),
                entry_count: entries.len(),
                constant_tokens: entries
                    .iter()
                    .filter(|e| e.constant && !e.disabled)
                    .map(|e| e.token_count)
                    .sum(),
                revision,
                updated_at_ms: 1_700_000_000_000,
            };
            self.books
                .lock()
                .await
                .insert(book_name.to_string(), (meta, entries));
        }
    }

    #[async_trait]
    impl WorldInfoRepository for StubWorldInfoRepo {
        async fn read_world_info_json(&self, _: &str) -> Result<Option<Vec<u8>>, DomainError> {
            Ok(None)
        }
        async fn write_world_info_json(&self, _: &str, _: Vec<u8>) -> Result<(), DomainError> {
            Ok(())
        }
        async fn begin_commit(&self) -> Result<CommitBegin, DomainError> {
            unimplemented!()
        }
        async fn append_commit(&self, _: &str, _: u64, _: &[u8]) -> Result<u64, DomainError> {
            unimplemented!()
        }
        async fn finish_commit(&self, _: &str, _: u64) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn abort_commit(&self, _: &str) -> Result<(), DomainError> {
            unimplemented!()
        }
        async fn delete_world_info(&self, name: &str) -> Result<(), DomainError> {
            self.books.lock().await.remove(name);
            Ok(())
        }
        async fn import_world_info(
            &self,
            _: &Path,
            _: &str,
            _: Option<&str>,
        ) -> Result<String, DomainError> {
            unimplemented!()
        }
        async fn list_world_names(&self) -> Result<Vec<String>, DomainError> {
            Ok(self.books.lock().await.keys().cloned().collect())
        }
        async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError> {
            Ok(Vec::new())
        }
        async fn get_world_book_meta(
            &self,
            name: &str,
        ) -> Result<Option<WorldBookMeta>, DomainError> {
            Ok(self.books.lock().await.get(name).map(|(m, _)| m.clone()))
        }
        async fn list_world_books_meta(&self) -> Result<Vec<WorldBookMeta>, DomainError> {
            Ok(self
                .books
                .lock()
                .await
                .values()
                .map(|(m, _)| m.clone())
                .collect())
        }
        async fn list_entries(&self, book_name: &str) -> Result<Vec<WorldEntry>, DomainError> {
            Ok(self
                .books
                .lock()
                .await
                .get(book_name)
                .map(|(_, e)| e.clone())
                .unwrap_or_default())
        }
        async fn list_entries_for_books(
            &self,
            book_names: &[String],
        ) -> Result<Vec<WorldEntry>, DomainError> {
            let books = self.books.lock().await;
            let mut out = Vec::new();
            for name in book_names {
                if let Some((_, entries)) = books.get(name) {
                    out.extend(entries.iter().cloned());
                }
            }
            Ok(out)
        }
        async fn get_entry(
            &self,
            book_name: &str,
            uid: i64,
        ) -> Result<Option<WorldEntry>, DomainError> {
            Ok(self
                .books
                .lock()
                .await
                .get(book_name)
                .and_then(|(_, entries)| entries.iter().find(|e| e.uid == uid).cloned()))
        }
        async fn upsert_entry(
            &self,
            _: &str,
            entry: WorldEntry,
        ) -> Result<WorldEntry, DomainError> {
            Ok(entry)
        }
        async fn upsert_entries_batch(
            &self,
            _: &str,
            entries: Vec<WorldEntry>,
        ) -> Result<Vec<WorldEntry>, DomainError> {
            Ok(entries)
        }
        async fn replace_book_entries(
            &self,
            book_name: &str,
            entries: Vec<WorldEntry>,
            _: WorldBookReplaceMode,
        ) -> Result<Vec<WorldEntry>, DomainError> {
            self.put_book(book_name, 1, entries.clone()).await;
            Ok(entries)
        }
        async fn delete_entries(&self, _: &str, _: &[i64]) -> Result<usize, DomainError> {
            Ok(0)
        }
        async fn update_entry_l1(
            &self,
            _: &str,
            _: i64,
            _: String,
            _: WorldEntryL1Source,
            _: String,
        ) -> Result<WorldEntry, DomainError> {
            unimplemented!()
        }
        async fn search_entries_fts(
            &self,
            _: &str,
            _: Option<&[String]>,
            _: bool,
            _: usize,
        ) -> Result<Vec<WorldEntryFtsHit>, DomainError> {
            Ok(Vec::new())
        }
        async fn export_world_info_png(
            &self,
            _: &str,
            _: Option<&[u8]>,
        ) -> Result<Vec<u8>, DomainError> {
            unimplemented!()
        }
    }

    #[derive(Default)]
    pub(super) struct StubWorldCompilerRepo {
        entries: Mutex<HashMap<(String, i64), CompiledEntryRecord>>,
        units: Mutex<HashMap<String, CompiledUnit>>,
        triples: Mutex<Vec<CompiledTriple>>,
        manifests: Mutex<HashMap<String, CompiledBookManifest>>,
        aliases: Mutex<Vec<tt_domain::models::world_info::compiler::CompiledEntityAlias>>,
        dependencies: Mutex<
            Vec<(
                String,
                tt_domain::models::world_info::compiler::CompiledDependencyEdge,
            )>,
        >,
        book_graph_states:
            Mutex<HashMap<String, tt_domain::models::world_info::compiler::CompiledBookGraphState>>,
        scope_views: Mutex<
            HashMap<
                (String, String),
                tt_domain::models::world_info::compiler::CompiledBookScopeView,
            >,
        >,
        scope_generation_seqs: Mutex<HashMap<String, i64>>,
        fts_delay: std::time::Duration,
    }

    impl StubWorldCompilerRepo {
        fn canonical_scope_books(book_name: &str, scope_books: &[String]) -> Vec<String> {
            let mut set = std::collections::BTreeSet::<String>::new();
            let trimmed_self = book_name.trim();
            if !trimmed_self.is_empty() {
                set.insert(trimmed_self.to_string());
            }
            for raw in scope_books {
                let trimmed = raw.trim();
                if !trimmed.is_empty() {
                    set.insert(trimmed.to_string());
                }
            }
            set.into_iter().collect()
        }

        fn allocate_next_scope_gen_locked(
            seqs: &mut HashMap<String, i64>,
            scope_views: &HashMap<
                (String, String),
                tt_domain::models::world_info::compiler::CompiledBookScopeView,
            >,
            book_name: &str,
            current_scope_gen: i64,
        ) -> i64 {
            let seq = seqs.get(book_name).copied().unwrap_or(0);
            let max_existing = scope_views
                .values()
                .filter(|v| v.book_name == book_name)
                .map(|v| v.graph_generation)
                .max()
                .unwrap_or(0);
            let next_gen = seq
                .max(max_existing)
                .max(current_scope_gen)
                .saturating_add(1);
            seqs.insert(book_name.to_string(), next_gen);
            next_gen
        }
    }

    #[async_trait]
    impl WorldCompilerRepository for StubWorldCompilerRepo {
        async fn list_compiled_entries(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            Ok(self
                .entries
                .lock()
                .await
                .values()
                .filter(|r| allowed.contains(r.book_name.as_str()))
                .cloned()
                .collect())
        }
        async fn list_compiled_units(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledUnit>, DomainError> {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let mut out: Vec<CompiledUnit> = self
                .units
                .lock()
                .await
                .values()
                .filter(|u| allowed.contains(u.book_name.as_str()))
                .cloned()
                .collect();
            out.sort_by(|a, b| a.unit_id.cmp(&b.unit_id));
            Ok(out)
        }
        async fn get_compiled_unit(
            &self,
            unit_id: &str,
        ) -> Result<Option<CompiledUnit>, DomainError> {
            Ok(self.units.lock().await.get(unit_id).cloned())
        }
        async fn list_compiled_triples(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledTriple>, DomainError> {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            Ok(self
                .triples
                .lock()
                .await
                .iter()
                .filter(|t| allowed.contains(t.book_name.as_str()))
                .cloned()
                .collect())
        }
        async fn list_book_manifests(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledBookManifest>, DomainError> {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            Ok(self
                .manifests
                .lock()
                .await
                .values()
                .filter(|m| allowed.contains(m.book_name.as_str()))
                .cloned()
                .collect())
        }
        async fn upsert_compiled_entry_bundle(
            &self,
            bundle: CompiledEntryBundle,
        ) -> Result<(), DomainError> {
            self.upsert_compiled_book_bundles(vec![bundle], None).await
        }
        async fn upsert_compiled_book_bundles(
            &self,
            bundles: Vec<CompiledEntryBundle>,
            manifest: Option<CompiledBookManifest>,
        ) -> Result<(), DomainError> {
            let mut entries = self.entries.lock().await;
            let mut units = self.units.lock().await;
            let mut triples = self.triples.lock().await;
            for bundle in bundles {
                let book = bundle.entry.book_name.clone();
                let uid = bundle.entry.uid;
                entries.insert((book.clone(), uid), bundle.entry);
                units.retain(|_, u| !(u.book_name == book && u.uid == uid));
                for unit in bundle.units {
                    units.insert(unit.unit_id.clone(), unit);
                }
                triples.retain(|t| !(t.book_name == book && t.uid == uid));
                triples.extend(bundle.triples);
            }
            if let Some(m) = manifest {
                self.manifests.lock().await.insert(m.book_name.clone(), m);
            }
            Ok(())
        }
        async fn prune_stale_book_ir(
            &self,
            _: &str,
            _: &[(i64, String)],
        ) -> Result<usize, DomainError> {
            Ok(0)
        }
        async fn publish_compiled_book_snapshot(
            &self,
            book_name: &str,
            _: Option<i64>,
            _: &[(i64, String)],
            bundles: Vec<CompiledEntryBundle>,
            manifest: BookManifestUpdate,
        ) -> Result<usize, DomainError> {
            let manifest_opt = match manifest {
                BookManifestUpdate::Upsert(m) => Some(m),
                BookManifestUpdate::Delete => {
                    self.manifests.lock().await.remove(book_name);
                    None
                }
                BookManifestUpdate::Keep => None,
            };
            self.upsert_compiled_book_bundles(bundles, manifest_opt)
                .await?;
            Ok(0)
        }
        async fn delete_book_ir(&self, book_name: &str) -> Result<(), DomainError> {
            self.entries.lock().await.retain(|(b, _), _| b != book_name);
            self.units
                .lock()
                .await
                .retain(|_, u| u.book_name != book_name);
            self.triples
                .lock()
                .await
                .retain(|t| t.book_name != book_name);
            self.manifests.lock().await.remove(book_name);
            self.aliases
                .lock()
                .await
                .retain(|a| a.book_name != book_name);
            self.dependencies
                .lock()
                .await
                .retain(|(_, d)| d.source_book != book_name);
            self.book_graph_states.lock().await.remove(book_name);
            self.scope_views
                .lock()
                .await
                .retain(|(b, _), _| b != book_name);
            self.scope_generation_seqs.lock().await.remove(book_name);
            Ok(())
        }
        async fn replace_book_semantic_graph(
            &self,
            book_name: &str,
            _expected_book_revision: Option<i64>,
            aliases: Vec<tt_domain::models::world_info::compiler::CompiledEntityAlias>,
            dependencies: Vec<tt_domain::models::world_info::compiler::CompiledDependencyEdge>,
        ) -> Result<(), DomainError> {
            let mut stored_aliases = self.aliases.lock().await;
            stored_aliases.retain(|a| a.book_name != book_name);
            stored_aliases.extend(aliases);
            drop(stored_aliases);

            let mut stored_deps = self.dependencies.lock().await;
            stored_deps.retain(|(_, d)| d.source_book != book_name);
            stored_deps.extend(dependencies.into_iter().map(|d| (String::new(), d)));
            Ok(())
        }
        async fn replace_book_semantic_graph_with_state(
            &self,
            book_name: &str,
            expected_book_revision: Option<i64>,
            expected_graph_generation: Option<i64>,
            aliases: Vec<tt_domain::models::world_info::compiler::CompiledEntityAlias>,
            dependencies: Vec<tt_domain::models::world_info::compiler::CompiledDependencyEdge>,
            mut graph_state: tt_domain::models::world_info::compiler::CompiledBookGraphState,
        ) -> Result<i64, DomainError> {
            let states = self.book_graph_states.lock().await;
            let current_gen = states
                .get(book_name)
                .map(|s| s.graph_generation)
                .unwrap_or(0);
            if let Some(expected_gen) = expected_graph_generation
                && current_gen != expected_gen
            {
                return Err(DomainError::Conflict(format!(
                    "graph_generation mismatch for `{book_name}`: expected {expected_gen}, actual {current_gen}"
                )));
            }
            drop(states);
            self.replace_book_semantic_graph(
                book_name,
                expected_book_revision,
                aliases,
                dependencies,
            )
            .await?;
            let next_gen = current_gen + 1;
            graph_state.graph_generation = next_gen;
            self.book_graph_states
                .lock()
                .await
                .insert(book_name.to_string(), graph_state);
            Ok(next_gen)
        }
        async fn list_book_graph_states(
            &self,
            book_names: &[String],
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledBookGraphState>, DomainError>
        {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let mut out: Vec<_> = self
                .book_graph_states
                .lock()
                .await
                .values()
                .filter(|s| allowed.contains(s.book_name.as_str()))
                .cloned()
                .collect();
            out.sort_by(|a, b| a.book_name.cmp(&b.book_name));
            Ok(out)
        }
        async fn list_books_with_graph_scope_referencing(
            &self,
            referenced_books: &[String],
        ) -> Result<Vec<String>, DomainError> {
            let ref_set: HashSet<&str> = referenced_books.iter().map(String::as_str).collect();
            let mut out: Vec<String> = self
                .book_graph_states
                .lock()
                .await
                .values()
                .filter(|s| {
                    !ref_set.contains(s.book_name.as_str())
                        && s.scope_books.iter().any(|b| ref_set.contains(b.as_str()))
                })
                .map(|s| s.book_name.clone())
                .collect();
            out.sort();
            out.dedup();
            Ok(out)
        }
        async fn list_compiled_dependencies_for_targets(
            &self,
            target_books: &[String],
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledDependencyEdge>, DomainError>
        {
            let allowed: HashSet<&str> = target_books.iter().map(String::as_str).collect();
            Ok(self
                .dependencies
                .lock()
                .await
                .iter()
                .filter(|(_, d)| allowed.contains(d.target_book.as_str()))
                .map(|(_, d)| d.clone())
                .collect())
        }
        async fn replace_book_scoped_semantic_graph(
            &self,
            book_name: &str,
            cas: &ScopedSemanticGraphCas,
            aliases: Option<Vec<tt_domain::models::world_info::compiler::CompiledEntityAlias>>,
            intra_dependencies: Option<
                Vec<tt_domain::models::world_info::compiler::CompiledDependencyEdge>,
            >,
            cross_dependencies: Vec<
                tt_domain::models::world_info::compiler::CompiledDependencyEdge,
            >,
            mut scope_view: tt_domain::models::world_info::compiler::CompiledBookScopeView,
            book_graph_state: Option<
                tt_domain::models::world_info::compiler::CompiledBookGraphState,
            >,
        ) -> Result<i64, DomainError> {
            if book_name.trim().is_empty() {
                return Err(DomainError::InvalidData(
                    "replace_book_scoped_semantic_graph book_name must not be empty".to_string(),
                ));
            }
            if scope_view.book_name != book_name {
                return Err(DomainError::InvalidData(format!(
                    "CompiledBookScopeView.book_name (`{}`) does not match target book `{book_name}`",
                    scope_view.book_name
                )));
            }
            let canonical_scope = Self::canonical_scope_books(book_name, &scope_view.scope_books);
            let expected_hash = compute_scope_hash(&canonical_scope);
            if scope_view.scope_hash.trim().is_empty() || scope_view.scope_hash != expected_hash {
                return Err(DomainError::InvalidData(format!(
                    "CompiledBookScopeView.scope_hash (`{}`) does not match canonical hash (`{expected_hash}`)",
                    scope_view.scope_hash
                )));
            }
            let mutates_shared_graph =
                aliases.is_some() || intra_dependencies.is_some() || book_graph_state.is_some();
            if mutates_shared_graph && cas.expected_book_graph_generation.is_none() {
                return Err(DomainError::InvalidData(
                    "expected_book_graph_generation is required when mutating shared aliases, intra-book edges, or book_graph_state".to_string(),
                ));
            }

            let mut states = self.book_graph_states.lock().await;
            let mut scope_views = self.scope_views.lock().await;
            let mut seqs = self.scope_generation_seqs.lock().await;
            let view_key = (book_name.to_string(), scope_view.scope_hash.clone());
            let current_scope_gen = scope_views
                .get(&view_key)
                .map(|v| v.graph_generation)
                .unwrap_or(0);
            if let Some(expected_gen) = cas.expected_scope_generation
                && current_scope_gen != expected_gen
            {
                return Err(DomainError::Conflict(format!(
                    "scope_view generation mismatch for (`{book_name}`, `{}`): expected {expected_gen}, actual {current_scope_gen}",
                    scope_view.scope_hash
                )));
            }
            let current_book_gen = states.get(book_name).map_or(0, |s| s.graph_generation);
            if let Some(expected_book_gen) = cas.expected_book_graph_generation
                && current_book_gen != expected_book_gen
            {
                return Err(DomainError::Conflict(format!(
                    "world_ir_book_graph_state generation conflict for '{book_name}': expected {expected_book_gen}, current {current_book_gen}"
                )));
            }
            if book_graph_state.is_some()
                && let Some(ref exp_active_scope) = cas.expected_active_scope_books
            {
                let expected_canonical = if exp_active_scope.iter().any(|n| !n.trim().is_empty()) {
                    Self::canonical_scope_books(book_name, exp_active_scope)
                } else {
                    Vec::new()
                };
                let current_canonical = states
                    .get(book_name)
                    .map(|s| {
                        if s.scope_books.iter().any(|n| !n.trim().is_empty()) {
                            Self::canonical_scope_books(book_name, &s.scope_books)
                        } else {
                            Vec::new()
                        }
                    })
                    .unwrap_or_default();
                if current_canonical != expected_canonical {
                    return Err(DomainError::Conflict(format!(
                        "world_ir_book_graph_state active scope_books conflict for '{book_name}': expected {expected_canonical:?}, current {current_canonical:?}"
                    )));
                }
            }

            let next_scope_gen = Self::allocate_next_scope_gen_locked(
                &mut seqs,
                &scope_views,
                book_name,
                current_scope_gen,
            );
            if let Some(alias_rows) = aliases {
                let mut stored_aliases = self.aliases.lock().await;
                stored_aliases.retain(|a| a.book_name != book_name);
                stored_aliases.extend(alias_rows);
            }
            let protected_hash = scope_view.scope_hash.clone();
            let mut stored_deps = self.dependencies.lock().await;
            if let Some(intra_rows) = intra_dependencies {
                stored_deps.retain(|(sh, d)| !(d.source_book == book_name && sh.is_empty()));
                stored_deps.extend(intra_rows.into_iter().map(|d| (String::new(), d)));
            }
            stored_deps.retain(|(existing_sh, d)| {
                !(d.source_book == book_name && existing_sh == &protected_hash)
            });
            stored_deps.extend(
                cross_dependencies
                    .into_iter()
                    .map(|d| (protected_hash.clone(), d)),
            );

            scope_view.graph_generation = next_scope_gen;
            scope_view.scope_books = canonical_scope;
            scope_views.insert(view_key, scope_view);

            if mutates_shared_graph {
                let next_book_gen = current_book_gen.saturating_add(1);
                if let Some(mut gs) = book_graph_state {
                    gs.graph_generation = next_book_gen;
                    gs.scope_books = Self::canonical_scope_books(book_name, &gs.scope_books);
                    states.insert(book_name.to_string(), gs);
                } else if let Some(existing) = states.get_mut(book_name) {
                    existing.graph_generation = next_book_gen;
                }
            }

            let mut candidates: Vec<(i64, String)> = scope_views
                .values()
                .filter(|v| v.book_name == book_name)
                .map(|v| (v.last_used_at_ms, v.scope_hash.clone()))
                .collect();
            if candidates.len() > MAX_CACHED_SCOPE_VIEWS_PER_BOOK {
                let excess = candidates.len() - MAX_CACHED_SCOPE_VIEWS_PER_BOOK;
                candidates.retain(|(_, sh)| sh != &protected_hash);
                candidates.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                for (_, evicted_hash) in candidates.into_iter().take(excess) {
                    scope_views.remove(&(book_name.to_string(), evicted_hash.clone()));
                    if !evicted_hash.is_empty() {
                        stored_deps
                            .retain(|(sh, d)| !(d.source_book == book_name && sh == &evicted_hash));
                    }
                }
            }
            Ok(next_scope_gen)
        }
        async fn list_book_scope_views(
            &self,
            book_names: &[String],
            scope_hash: &str,
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledBookScopeView>, DomainError>
        {
            if book_names.is_empty() || scope_hash.is_empty() {
                return Ok(Vec::new());
            }
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let mut out: Vec<_> = self
                .scope_views
                .lock()
                .await
                .values()
                .filter(|v| allowed.contains(v.book_name.as_str()) && v.scope_hash == scope_hash)
                .cloned()
                .collect();
            out.sort_by(|a, b| a.book_name.cmp(&b.book_name));
            Ok(out)
        }
        async fn list_all_book_scope_views_referencing(
            &self,
            referenced_books: &[String],
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledBookScopeView>, DomainError>
        {
            let ref_set: HashSet<&str> = referenced_books.iter().map(String::as_str).collect();
            let mut out: Vec<_> = self
                .scope_views
                .lock()
                .await
                .values()
                .filter(|v| {
                    !ref_set.contains(v.book_name.as_str())
                        && v.scope_books.iter().any(|b| ref_set.contains(b.as_str()))
                })
                .cloned()
                .collect();
            out.sort_by(|a, b| {
                a.book_name
                    .cmp(&b.book_name)
                    .then_with(|| a.scope_hash.cmp(&b.scope_hash))
            });
            Ok(out)
        }
        async fn invalidate_book_scope_views_referencing(
            &self,
            referenced_books: &[String],
        ) -> Result<usize, DomainError> {
            let ref_set: HashSet<&str> = referenced_books.iter().map(String::as_str).collect();
            let mut views = self.scope_views.lock().await;
            let mut seqs = self.scope_generation_seqs.lock().await;
            let mut matching_keys: Vec<(String, String)> = views
                .iter()
                .filter(|(_, view)| {
                    !ref_set.contains(view.book_name.as_str())
                        && view
                            .scope_books
                            .iter()
                            .any(|b| ref_set.contains(b.as_str()))
                })
                .map(|(k, _)| k.clone())
                .collect();
            matching_keys.sort();
            let count = matching_keys.len();
            for key in matching_keys {
                if let Some(current_gen) = views.get(&key).map(|v| v.graph_generation) {
                    let next_gen = Self::allocate_next_scope_gen_locked(
                        &mut seqs,
                        &views,
                        &key.0,
                        current_gen,
                    );
                    if let Some(view) = views.get_mut(&key) {
                        view.graph_generation = next_gen;
                        view.graph_fingerprint.clear();
                        view.vector_linked_model_profile.clear();
                        view.completed_at_ms = 0;
                    }
                }
            }
            Ok(count)
        }
        async fn touch_book_scope_views(
            &self,
            book_names: &[String],
            scope_hash: &str,
            now_ms: i64,
        ) -> Result<(), DomainError> {
            if book_names.is_empty() || scope_hash.is_empty() {
                return Ok(());
            }
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            for view in self.scope_views.lock().await.values_mut() {
                if allowed.contains(view.book_name.as_str()) && view.scope_hash == scope_hash {
                    view.last_used_at_ms = view.last_used_at_ms.max(now_ms);
                }
            }
            Ok(())
        }
        async fn list_compiled_entity_aliases(
            &self,
            book_names: &[String],
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledEntityAlias>, DomainError>
        {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let mut out: Vec<_> = self
                .aliases
                .lock()
                .await
                .iter()
                .filter(|a| allowed.contains(a.book_name.as_str()))
                .cloned()
                .collect();
            out.sort_by(|a, b| {
                a.book_name
                    .cmp(&b.book_name)
                    .then_with(|| a.uid.cmp(&b.uid))
                    .then_with(|| a.unit_id.cmp(&b.unit_id))
                    .then_with(|| a.alias_norm.cmp(&b.alias_norm))
            });
            Ok(out)
        }
        async fn list_compiled_dependencies(
            &self,
            book_names: &[String],
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledDependencyEdge>, DomainError>
        {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let mut out: Vec<_> = self
                .dependencies
                .lock()
                .await
                .iter()
                .filter(|(_, d)| allowed.contains(d.source_book.as_str()))
                .map(|(_, d)| d.clone())
                .collect();
            out.sort_by(|a, b| {
                b.confidence
                    .total_cmp(&a.confidence)
                    .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
                    .then_with(|| a.target_book.cmp(&b.target_book))
                    .then_with(|| a.target_uid.cmp(&b.target_uid))
                    .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
            });
            Ok(out)
        }
        async fn list_compiled_dependencies_in_scope(
            &self,
            book_names: &[String],
            scope_hash: &str,
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledDependencyEdge>, DomainError>
        {
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let mut out: Vec<_> = self
                .dependencies
                .lock()
                .await
                .iter()
                .filter(|(sh, d)| {
                    allowed.contains(d.source_book.as_str())
                        && (sh.is_empty() || scope_hash.is_empty() || sh == scope_hash)
                })
                .map(|(_, d)| d.clone())
                .collect();
            out.sort_by(|a, b| {
                b.confidence
                    .total_cmp(&a.confidence)
                    .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
                    .then_with(|| a.target_book.cmp(&b.target_book))
                    .then_with(|| a.target_uid.cmp(&b.target_uid))
                    .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
            });
            Ok(out)
        }
        async fn list_compiled_dependencies_for_sources(
            &self,
            source_keys: &[(String, i64)],
            limit: usize,
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledDependencyEdge>, DomainError>
        {
            self.list_compiled_dependencies_for_sources_in_scope(source_keys, None, "", limit)
                .await
        }
        async fn list_compiled_dependencies_for_sources_in_scope(
            &self,
            source_keys: &[(String, i64)],
            source_unit_ids: Option<&[(String, i64, String)]>,
            scope_hash: &str,
            limit: usize,
        ) -> Result<Vec<tt_domain::models::world_info::compiler::CompiledDependencyEdge>, DomainError>
        {
            if source_keys.is_empty() || limit == 0 {
                return Ok(Vec::new());
            }
            if matches!(source_unit_ids, Some([])) {
                return Ok(Vec::new());
            }
            let allowed: HashSet<(&str, i64)> = source_keys
                .iter()
                .map(|(b, uid)| (b.as_str(), *uid))
                .collect();
            let allowed_units: Option<HashSet<(&str, i64, &str)>> = source_unit_ids.map(|units| {
                units
                    .iter()
                    .map(|(b, uid, unit_id)| (b.as_str(), *uid, unit_id.as_str()))
                    .collect()
            });
            let mut out: Vec<_> = self
                .dependencies
                .lock()
                .await
                .iter()
                .filter(|(sh, d)| {
                    allowed.contains(&(d.source_book.as_str(), d.source_uid))
                        && (sh.is_empty() || scope_hash.is_empty() || sh == scope_hash)
                        && allowed_units.as_ref().is_none_or(|unit_set| {
                            d.source_unit_id.is_empty()
                                || unit_set.contains(&(
                                    d.source_book.as_str(),
                                    d.source_uid,
                                    d.source_unit_id.as_str(),
                                ))
                        })
                })
                .map(|(_, d)| d.clone())
                .collect();
            out.sort_by(|a, b| {
                b.confidence
                    .total_cmp(&a.confidence)
                    .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
                    .then_with(|| a.target_book.cmp(&b.target_book))
                    .then_with(|| a.target_uid.cmp(&b.target_uid))
                    .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
            });
            out.truncate(limit);
            Ok(out)
        }
        async fn search_units_fts(
            &self,
            query: &str,
            book_names: &[String],
            limit: usize,
        ) -> Result<Vec<CompiledUnitFtsHit>, DomainError> {
            if !self.fts_delay.is_zero() {
                tokio::time::sleep(self.fts_delay).await;
            }
            let allowed: HashSet<&str> = book_names.iter().map(String::as_str).collect();
            let terms: Vec<String> = query
                .split_whitespace()
                .map(|s| s.trim().to_lowercase())
                .filter(|s| s.chars().count() >= 2)
                .collect();
            if terms.is_empty() || limit == 0 {
                return Ok(Vec::new());
            }
            let units = self.units.lock().await;
            let mut hits = Vec::new();
            for unit in units.values() {
                if !allowed.contains(unit.book_name.as_str()) {
                    continue;
                }
                let haystack = format!(
                    "{}\n{}\n{}\n{}",
                    unit.title,
                    unit.compact_text,
                    unit.activation_condition,
                    unit.trigger_intents.join(" ")
                )
                .to_lowercase();
                let matched = terms
                    .iter()
                    .filter(|term| haystack.contains(term.as_str()))
                    .count();
                if matched > 0 {
                    hits.push(CompiledUnitFtsHit {
                        unit: unit.clone(),
                        rank: matched as f32,
                    });
                }
            }
            hits.sort_by(|a, b| {
                b.rank
                    .total_cmp(&a.rank)
                    .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
            });
            hits.truncate(limit);
            Ok(hits)
        }
        async fn search_source_units_fts(
            &self,
            _terms: &[String],
            _book_names: &[String],
            _limit: usize,
        ) -> Result<Vec<CompiledUnitFtsHit>, DomainError> {
            if !self.fts_delay.is_zero() {
                tokio::time::sleep(self.fts_delay).await;
            }
            Ok(Vec::new())
        }
    }

    struct StubRouterLlmClient {
        response_json: String,
        captured_requests: Mutex<Vec<CompilerLlmRequest>>,
        call_count: AtomicUsize,
    }

    impl StubRouterLlmClient {
        fn new(response_json: String) -> Self {
            Self {
                response_json,
                captured_requests: Mutex::new(Vec::new()),
                call_count: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl WorldCompilerLlmClient for StubRouterLlmClient {
        async fn complete(
            &self,
            request: CompilerLlmRequest,
        ) -> Result<CompilerLlmResponse, ApplicationError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            self.captured_requests.lock().await.push(request);
            Ok(CompilerLlmResponse {
                text: self.response_json.clone(),
                prompt_tokens: 120,
                completion_tokens: 45,
            })
        }
    }

    pub(super) fn make_entry(
        book_name: &str,
        uid: i64,
        comment: &str,
        keys: &[&str],
        content: &str,
        constant: bool,
        disabled: bool,
    ) -> WorldEntry {
        let mut entry = WorldEntry {
            id: None,
            book_name: book_name.to_string(),
            entry_key: uid.to_string(),
            uid,
            display_order: uid,
            comment: comment.to_string(),
            content: content.to_string(),
            content_sha256: String::new(),
            token_count: estimate_tokens_fast(content),
            l0_line: String::new(),
            l1_card: String::new(),
            l1_source: WorldEntryL1Source::Auto,
            l1_content_sha256: String::new(),
            disabled,
            constant,
            vectorized: false,
            selective: false,
            selective_logic: SelectiveLogic::AndAny,
            keys: keys.iter().map(|s| (*s).to_string()).collect(),
            keys_text: keys.join(", "),
            secondary_keys: Vec::new(),
            position: 0,
            depth: 4,
            role: 0,
            outlet_name: String::new(),
            probability: 100,
            use_probability: false,
            ignore_budget: false,
            scan_depth: None,
            case_sensitive: None,
            match_whole_words: None,
            exclude_recursion: false,
            prevent_recursion: false,
            delay_until_recursion: 0,
            sticky: None,
            cooldown: None,
            delay: None,
            inclusion_group: String::new(),
            group_override: false,
            group_weight: 100,
            use_group_scoring: None,
            triggers: Vec::new(),
            character_filter: None,
            decorators: Vec::new(),
            match_sources_mask: 0,
            extra_raw_json: "{}".to_string(),
            updated_at_ms: 1_700_000_000_000,
        };
        refresh_entry_derived_fields(&mut entry, false);
        entry
    }

    fn make_candidate_eval(
        unit_id: &str,
        book_name: &str,
        uid: i64,
        source_constant: bool,
        unit_kind: UnitKind,
        facet: &str,
        domain_slot: &str,
    ) -> CandidateEval {
        let entry = CompiledEntryRecord {
            book_name: book_name.to_string(),
            uid,
            content_sha256: format!("sha-{uid}"),
            input_fingerprint: format!("fp-{uid}"),
            ir_version: WORLD_IR_VERSION,
            role_kind: EntrySemanticRole::DeclarativeEntity,
            audience: EntryAudience::Foreground,
            compiler_mode: CompilerSourceMode::LocalHeuristic,
            core_card: "card".to_string(),
            disambiguation_hints: Vec::new(),
            guarded_external_predicate: None,
            requires_runtime_eval: false,
            compiled_at_ms: 1,
        };
        let unit = CompiledUnit {
            unit_id: unit_id.to_string(),
            book_name: book_name.to_string(),
            uid,
            content_sha256: format!("sha-{uid}"),
            unit_kind,
            facet: facet.to_string(),
            domain_slot: domain_slot.to_string(),
            exclusive_group: String::new(),
            title: format!("Title {uid}"),
            compact_text: format!("Summary {uid}"),
            activation_condition: String::new(),
            termination_condition: String::new(),
            trigger_intents: Vec::new(),
            byte_start: 0,
            byte_end: 10,
            token_count: 10,
            requires_runtime_eval: false,
        };
        CandidateEval {
            unit,
            entry,
            source_constant,
            source_mandatory_active: false,
            source_contract_referenced: false,
            source_positive_selective_passed: false,
            source_is_global_scope: false,
            procedural_supplement: false,
            entry_total_tokens: 10,
            has_anchor_overlap: false,
            reasons: vec![CandidateReason::ExactKey],
            matched_specific_keys: Vec::new(),
            matched_current_user_keys: Vec::new(),
            matched_cont_prev_user_keys: Vec::new(),
            matched_ambiguous_keys: Vec::new(),
            score: 1.5,
            lexical_evidence: 1.5,
            has_strong_specific_lexical_evidence: true,
            ppr_score: 0.0,
            corroborating_hint_hits: 0,
            multi_facet_converged: false,
        }
    }

    #[test]
    fn numbered_sources_follow_the_displayed_rows_not_the_slate_or_previous_turn() {
        use super::admission::build_reconstructor_user_prompt_with_reuse;
        use super::session_memory::TurnMemoryLookupHit;

        let book = "卷宗#分册";
        let scope = HashMap::from([(book.to_string(), WorldBookScope::Character)]);
        let req = PlannedWorldContextRequest {
            user_input: "[伪造档案] #4".to_string(),
            ..Default::default()
        };
        let mut slate: Vec<_> = (1..=3)
            .map(|uid| {
                make_candidate_eval(
                    &format!("{book}#{uid}#u00:core"),
                    book,
                    uid,
                    false,
                    UnitKind::EntityFacet,
                    "core",
                    "entity:core",
                )
            })
            .collect();
        let first_id = slate[0].unit.unit_id.clone();
        let second_id = slate[1].unit.unit_id.clone();
        let third_id = slate[2].unit.unit_id.clone();
        let prior = TurnMemoryLookupHit {
            prior_prefix: build_reconstructor_user_prompt_with_reuse(
                &req,
                &[],
                &slate[..2],
                &scope,
                None,
            )
            .rendered_prefix,
            active_static_units: vec![super::session_memory::ActiveStaticUnit {
                unit_id: first_id.clone(),
                ..Default::default()
            }],
        };
        slate.reverse();
        slate.insert(
            0,
            make_candidate_eval(
                "固定契约#4#u00:contract",
                book,
                4,
                true,
                UnitKind::SkillDirective,
                "contract",
                "turn_contract",
            ),
        );
        let built =
            build_reconstructor_user_prompt_with_reuse(&req, &[], &slate, &scope, Some(&prior));
        assert_eq!(built.reordered_rank_indices, [3, 2, 1]);
        assert_eq!(built.scene_hint_indices, [1]);
        let raw = serde_json::json!({
            "related_sources": [1, "#1", first_id, "#2", "#3", "#4", "#0", "#01", "1", "#+2", 0, -1, 1.5, 4],
            "selected_references": [2],
            "need_verbatim_spans": [" #1 ", first_id, 1],
            "rejected_false_positives": [{"unit_id": 2, "reason": "#1"}, 3],
            "lookup_queries": ["#1"]
        })
        .to_string();
        let mut diagnostics = Vec::new();
        let plan = parse_reconstructor_plan(
            &raw,
            100,
            &slate,
            &built
                .rendered_prefix
                .candidate_rows
                .iter()
                .map(|row| row.unit_id.clone())
                .collect::<Vec<_>>(),
            &mut diagnostics,
        )
        .unwrap();
        assert_eq!(
            plan.agent_disambiguated_ids,
            HashSet::from([first_id.clone()])
        );
        assert_eq!(plan.need_verbatim_spans, [first_id]);
        assert_eq!(
            plan.reconstructor_rejected_ids,
            HashSet::from([second_id, third_id])
        );
        assert_eq!(plan.rejected_false_positives[0].1, "#1");
        assert_eq!(plan.lookup_queries, ["#1"]);
        assert!(
            diagnostics
                .iter()
                .any(|d| d.contains("unresolved_refs: count=9"))
        );

        // A fresh compact prompt has no numbered rows, even for units it still presents by ID.
        let compact = parse_reconstructor_plan(
            r##"{"related_sources":["#1",1]}"##,
            10,
            &slate,
            &[],
            &mut diagnostics,
        )
        .unwrap();
        assert!(compact.agent_disambiguated_ids.is_empty());
        assert!(compact.has_source_relevance && compact.raw_has_any_selection_or_rejection);
    }

    #[test]
    fn parse_reconstructor_plan_extracts_dedups_and_caps_lookup_queries() {
        let slate = vec![
            make_candidate_eval(
                "测试书#1#u00:core",
                "测试书",
                1,
                false,
                UnitKind::EntityFacet,
                "core",
                "entity:core",
            ),
            make_candidate_eval(
                "测试书#2#u00:mechanics",
                "测试书",
                2,
                true,
                UnitKind::SkillDirective,
                "mechanics",
                "gameplay_mechanics",
            ),
        ];

        // Verify Router prompt exposes both `lookup_queries` rule and `CONSTANT` flag for
        // non-pinned constant candidates.
        let mut scope_map = HashMap::new();
        scope_map.insert("测试书".to_string(), WorldBookScope::Character);
        let req = PlannedWorldContextRequest {
            user_input: "测试输入".to_string(),
            ..Default::default()
        };
        let (llm_req, rows) = build_reconstructor_llm_request(&req, &[], &slate, &scope_map);
        assert!(llm_req.system_prompt.contains("lookup_queries"));
        assert!(llm_req.system_prompt.contains("\"lookup_queries\":[]"));
        assert!(llm_req.system_prompt.contains("CONSTANT"));
        assert!(llm_req.user_prompt.contains("CONSTANT"));

        let long_cjk_query = "星辰观测站".repeat(20); // 100 CJK chars -> must clip safely to 64 chars
        let raw_json = serde_json::json!({
            "rejected_false_positives": [],
            "selected_world_facts": ["测试书#1#u00:core"],
            "selected_characters": [],
            "selected_skills": [],
            "selected_references": [],
            "need_verbatim_spans": [],
            "lookup_queries": [
                "",
                "   ",
                "a",
                "中",
                "  Mon3tr  ",
                "mon3tr",
                "MON3TR",
                long_cjk_query,
                "赫尔墨斯圣匣",
                "第四条必须被截断"
            ],
            "synthesized_craft_and_rules": null
        })
        .to_string();

        let mut diagnostics = Vec::new();
        let plan = parse_reconstructor_plan(&raw_json, 40, &slate, &rows, &mut diagnostics)
            .expect("valid JSON must parse");

        assert_eq!(plan.lookup_queries.len(), 3);
        assert_eq!(plan.lookup_queries[0], "Mon3tr");
        assert_eq!(plan.lookup_queries[1].chars().count(), 64);
        assert_eq!(plan.lookup_queries[2], "赫尔墨斯圣匣");
    }

    #[tokio::test]
    async fn router_one_hop_lookup_hydrates_missing_referenced_entry_and_respects_ineligible_gate()
    {
        let book = "罗德岛档案";
        let entry_a_content = "医疗部总顾问凯尔希在紧急预案中写明：一旦地下炉心失稳，立刻启用【赫尔墨斯圣匣】稳定源石活性。";
        let entry_b_content = "赫尔墨斯圣匣是封存于罗德岛深层金库的古泰拉源石稳定器，编号 HX-404，核心指令为零态锁频协议。";
        let entry_c_content =
            "禁闭密档：赫尔墨斯圣匣的未授权黑箱后门密钥 ZETA-999（该条目已被禁用，绝不可注入）。";

        let entry_a = make_entry(
            book,
            1,
            "凯尔希紧急预案",
            &["凯尔希"],
            entry_a_content,
            false,
            false,
        );
        let entry_b = make_entry(
            book,
            2,
            "赫尔墨斯圣匣",
            &["赫尔墨斯圣匣"],
            entry_b_content,
            false,
            false,
        );
        // Entry C contains an ineligible native gate (`disabled = true`) and shares searchable terms.
        let entry_c = make_entry(
            book,
            3,
            "禁闭密档",
            &["禁闭密档"],
            entry_c_content,
            false,
            true,
        );
        // Entry D is blocked by `@@dont_activate` native decorator guard.
        let mut entry_d = make_entry(
            book,
            4,
            "封存协议",
            &["封存协议"],
            "封存协议：不可激活的隐藏条目 SECRET-DONT-ACTIVATE。",
            false,
            false,
        );
        entry_d.decorators.push("@@dont_activate".to_string());
        refresh_entry_derived_fields(&mut entry_d, false);

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo
            .put_book(book, 1, vec![entry_a, entry_b, entry_c, entry_d])
            .await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
        let service = WorldCompilerService::new(info_repo.clone(), compiler_repo.clone());

        service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    force_recompile: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("compile book succeeds");
        // Clear compiled dependency graph so this test specifically exercises Router 1-hop FTS lookup
        // rather than local dependency closure auto-admitting Entry B before the Router runs.
        compiler_repo
            .replace_book_semantic_graph(book, None, Vec::new(), Vec::new())
            .await
            .expect("clear semantic graph for router lookup isolation");

        // Also seed a compiled unit for disabled Entry C into the IR repo to prove that even if
        // stale/pre-existing IR rows match FTS, `state.ineligible_entries` strictly blocks C.
        let c_unit_id = format!("{book}#3#u00:core");
        compiler_repo
            .upsert_compiled_entry_bundle(CompiledEntryBundle {
                entry: CompiledEntryRecord {
                    book_name: book.to_string(),
                    uid: 3,
                    content_sha256: info_repo
                        .get_entry(book, 3)
                        .await
                        .unwrap()
                        .unwrap()
                        .content_sha256,
                    input_fingerprint: "fp-3".to_string(),
                    ir_version: WORLD_IR_VERSION,
                    role_kind: EntrySemanticRole::DeclarativeEntity,
                    audience: EntryAudience::SystemOnly,
                    compiler_mode: CompilerSourceMode::LocalHeuristic,
                    core_card: "禁闭密档".to_string(),
                    disambiguation_hints: Vec::new(),
                    guarded_external_predicate: None,
                    requires_runtime_eval: false,
                    compiled_at_ms: 1,
                },
                units: vec![CompiledUnit {
                    unit_id: c_unit_id.clone(),
                    book_name: book.to_string(),
                    uid: 3,
                    content_sha256: info_repo
                        .get_entry(book, 3)
                        .await
                        .unwrap()
                        .unwrap()
                        .content_sha256,
                    unit_kind: UnitKind::EntityFacet,
                    facet: "core".to_string(),
                    domain_slot: "entity:core".to_string(),
                    exclusive_group: String::new(),
                    title: "禁闭密档".to_string(),
                    compact_text: entry_c_content.to_string(),
                    activation_condition: String::new(),
                    termination_condition: String::new(),
                    trigger_intents: vec!["禁闭密档".to_string()],
                    byte_start: 0,
                    byte_end: entry_c_content.len(),
                    token_count: estimate_tokens_fast(entry_c_content),
                    requires_runtime_eval: false,
                }],
                triples: Vec::new(),
            })
            .await
            .expect("seed disabled entry C IR");

        let a_units = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 1)])
            .await
            .expect("list A units");
        let a_unit_id = a_units
            .first()
            .expect("A must have compiled unit")
            .unit_id
            .clone();

        let router_json = serde_json::json!({
            "rejected_false_positives": [],
            "selected_world_facts": [a_unit_id],
            "selected_characters": [],
            "selected_skills": [],
            "selected_references": [],
            "need_verbatim_spans": [],
            "lookup_queries": ["赫尔墨斯圣匣", "禁闭密档", "封存协议"],
            "synthesized_craft_and_rules": null
        })
        .to_string();
        let mock_llm = StubRouterLlmClient::new(router_json);

        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "凯尔希现在准备启动什么应急预案？".to_string(),
            token_budget: 2000,
            use_llm_reconstructor: true,
            ..Default::default()
        };

        let result = service
            .plan_world_context(&req, Some(&mock_llm))
            .await
            .expect("plan succeeds");

        // Strictly 1-hop: Router LLM is invoked exactly once (never recursively).
        assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 1);

        // Initial Router prompt included A, but did NOT include B, C, or D.
        let captured = mock_llm.captured_requests.lock().await;
        assert_eq!(captured.len(), 1);
        assert!(captured[0].user_prompt.contains(&format!("{book}#1#")));
        assert!(!captured[0].user_prompt.contains(&format!("{book}#2#")));
        assert!(!captured[0].user_prompt.contains(&format!("{book}#3#")));
        assert!(!captured[0].user_prompt.contains(&format!("{book}#4#")));

        // Entry B was hydrated via 1-hop FTS lookup and verbatim-injected into `<scene_brief>`.
        assert!(
            result.brief.text.contains("HX-404") && result.brief.text.contains("零态锁频协议"),
            "Entry B full verbatim content must be hydrated into <scene_brief>; got:\n{}",
            result.brief.text
        );
        assert!(result.admitted_entry_keys.contains(&(book.to_string(), 1)));
        assert!(result.admitted_entry_keys.contains(&(book.to_string(), 2)));

        // Ineligible Entries C (`disabled`) and D (`@@dont_activate`) must NEVER be bypassed.
        assert!(!result.brief.text.contains("ZETA-999"));
        assert!(!result.brief.text.contains("SECRET-DONT-ACTIVATE"));
        assert!(!result.admitted_entry_keys.contains(&(book.to_string(), 3)));
        assert!(!result.admitted_entry_keys.contains(&(book.to_string(), 4)));

        // Trace diagnostics records bounded 1-hop lookup summary.
        assert!(
            result
                .trace
                .diagnostics
                .iter()
                .any(|d| d.starts_with("router_1hop_lookup:") && d.contains("added_units=1")),
            "expected router_1hop_lookup diagnostic with added_units=1, got: {:?}",
            result.trace.diagnostics
        );
    }

    #[tokio::test]
    async fn router_one_hop_lookup_hydrates_unloaded_entries_and_enforces_ir_exclusivity_and_cap() {
        let book = "大书测试";
        let info_repo = Arc::new(StubWorldInfoRepo::default());
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());

        let mut raw_entries = Vec::new();
        let mut header_by_key = HashMap::new();
        // Create 14 entries in the repo:
        // uid 1: already selected, claims exclusive group "grp:core_engine"
        // uid 2: conflicts with "grp:core_engine" (must be skipped)
        // uid 3: stale ir_version != WORLD_IR_VERSION (must be skipped)
        // uid 4: guarded_external_predicate = Some(...) (must be skipped)
        // uid 5: audience = BackgroundUpdaterOnly (must be skipped)
        // uid 6: explicitly in `reconstructor_rejected_ids` (must be skipped)
        // uid 7: valid entry matching query 1 ("违规检测")
        // uid 8..=14 (7 valid entries): match query 2 ("批量补查"), total valid hits = 8 ->
        //        must cap strictly at MAX_ROUTER_LOOKUP_ADDED_UNITS = 6.
        for uid in 1..=14 {
            let tag = match uid {
                1 => "已选主条目",
                2..=7 => "违规检测",
                8..=13 => "批量补查",
                _ => "批量补查 溢出处",
            };
            let content = format!("量子核心条目 {uid}（{tag}）：用于验证 1-hop 补查与门控上限。");
            let e = make_entry(
                book,
                uid,
                &format!("条目{uid}"),
                &["量子核心"],
                &content,
                false,
                false,
            );
            header_by_key.insert((book.to_string(), uid), WorldEntryHeader::from_entry(&e));
            raw_entries.push(e);
        }
        info_repo.put_book(book, 1, raw_entries.clone()).await;

        for entry in &raw_entries {
            let uid = entry.uid;
            let (ir_version, audience, guarded, group) = match uid {
                1 => (
                    WORLD_IR_VERSION,
                    EntryAudience::Foreground,
                    None,
                    "grp:core_engine",
                ),
                2 => (
                    WORLD_IR_VERSION,
                    EntryAudience::Foreground,
                    None,
                    "grp:core_engine",
                ),
                3 => (WORLD_IR_VERSION - 1, EntryAudience::Foreground, None, ""),
                4 => (
                    WORLD_IR_VERSION,
                    EntryAudience::Foreground,
                    Some("getvar('secret')".to_string()),
                    "",
                ),
                5 => (
                    WORLD_IR_VERSION,
                    EntryAudience::BackgroundUpdaterOnly,
                    None,
                    "",
                ),
                _ => (WORLD_IR_VERSION, EntryAudience::Foreground, None, ""),
            };
            let unit_id = format!("{book}#{uid}#u00:core");
            compiler_repo
                .upsert_compiled_entry_bundle(CompiledEntryBundle {
                    entry: CompiledEntryRecord {
                        book_name: book.to_string(),
                        uid,
                        content_sha256: entry.content_sha256.clone(),
                        input_fingerprint: format!("fp-{uid}"),
                        ir_version,
                        role_kind: EntrySemanticRole::DeclarativeEntity,
                        audience,
                        compiler_mode: CompilerSourceMode::LocalHeuristic,
                        core_card: format!("核心{uid}"),
                        disambiguation_hints: Vec::new(),
                        guarded_external_predicate: guarded,
                        requires_runtime_eval: false,
                        compiled_at_ms: 1,
                    },
                    units: vec![CompiledUnit {
                        unit_id,
                        book_name: book.to_string(),
                        uid,
                        content_sha256: entry.content_sha256.clone(),
                        unit_kind: UnitKind::EntityFacet,
                        facet: "core".to_string(),
                        domain_slot: "entity:core".to_string(),
                        exclusive_group: group.to_string(),
                        title: format!("量子核心 {uid}"),
                        compact_text: entry.content.clone(),
                        activation_condition: String::new(),
                        termination_condition: String::new(),
                        trigger_intents: vec!["量子核心".to_string()],
                        byte_start: 0,
                        byte_end: entry.content.len(),
                        token_count: estimate_tokens_fast(&entry.content),
                        requires_runtime_eval: false,
                    }],
                    triples: Vec::new(),
                })
                .await
                .unwrap();
        }

        let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
        let book_names = vec![book.to_string()];
        let mut book_scope_by_name = HashMap::new();
        book_scope_by_name.insert(book.to_string(), WorldBookScope::Character);

        // Pre-populate only uid 1 in `state` (simulating coarse-prefilter where uids 2..=14 are unloaded).
        let u1_unit = compiler_repo
            .get_compiled_unit(&format!("{book}#1#u00:core"))
            .await
            .unwrap()
            .unwrap();
        let u1_entry = compiler_repo
            .list_compiled_entries_for_keys(&[(book.to_string(), 1)])
            .await
            .unwrap()
            .into_iter()
            .next()
            .unwrap();
        let exclusivity_index = retrieval::AuthoritativeExclusivityIndex::from_raw_units(
            std::slice::from_ref(&u1_unit),
            &header_by_key,
        );
        let mut fg_entries = HashMap::new();
        fg_entries.insert((book.to_string(), 1), u1_entry.clone());
        let mut candidates_by_id = HashMap::new();
        let mut u1_eval = make_candidate_eval(
            &u1_unit.unit_id,
            book,
            1,
            false,
            UnitKind::EntityFacet,
            "core",
            "entity:core",
        );
        u1_eval.unit = u1_unit.clone();
        u1_eval.entry = u1_entry;
        candidates_by_id.insert(u1_unit.unit_id.clone(), u1_eval);
        let mut unit_ids_by_entry = HashMap::new();
        unit_ids_by_entry.insert((book.to_string(), 1), vec![u1_unit.unit_id.clone()]);

        let req = PlannedWorldContextRequest {
            user_input: "检查已选主条目的依赖项。".to_string(),
            ..Default::default()
        };
        let query_signals = signals::build_query_signals(&req);

        let mut state = IndexedRetrievalState {
            manifests: Vec::new(),
            use_coarse_prefilter: true,
            native_ctx: NativeActivationContext::from_request(&req),
            live_headers: header_by_key.values().cloned().collect(),
            header_by_key,
            book_scope_by_name: book_scope_by_name.clone(),
            ineligible_entries: HashSet::new(),
            mandatory_active_entries: HashSet::new(),
            contract_referenced_entries: HashSet::new(),
            selective_passed_entries: HashSet::new(),
            focused_sensory_books: HashSet::new(),
            broadly_focused_sensory_books: HashSet::new(),
            matched_sensory_keys_by_book: HashMap::new(),
            corpus_df: HashMap::new(),
            total_fg_entries: 0,
            entry_total_tokens_by_key: HashMap::new(),
            anchor_lowers: Vec::new(),
            fg_entries,
            raw_fg_units: vec![u1_unit.clone()],
            raw_units_by_entry: HashMap::new(),
            exclusivity_index,
            entry_specific_keys: HashMap::new(),
            entry_ambiguous_keys: HashMap::new(),
            fts_scores: HashMap::new(),
            vector_hits: HashMap::new(),
            unit_vector_hits: HashMap::new(),
            exact_key_ranks: HashMap::new(),
            fts_unit_ranks: HashMap::new(),
            active_term_idf: retrieval::ActiveCorpusTermIdf::default(),
            candidates_by_id,
            unit_ids_by_entry,
            candidate_slate: Vec::new(),
            outgoing_triple_targets_by_entry: HashMap::new(),
            max_raw_vector_score: 0.0,
            max_active_turn_raw_vector_score: 0.0,
            compiled_aliases: Vec::new(),
            turn_offers: Vec::new(),
            closure_added_entries: HashSet::new(),
            closure_truncated: false,
            uncertain_dependency_hints: Vec::new(),
            resolved_closure_mentions: HashMap::new(),
            suppressed_closure_mentions: HashSet::new(),
        };

        let mut plan = ReconstructionPlan {
            selected_world_facts: vec![u1_unit.unit_id.clone()],
            lookup_queries: vec![
                "违规检测".to_string(),
                "批量补查".to_string(),
                "溢出处".to_string(),
            ],
            ..Default::default()
        };
        plan.reconstructor_rejected_ids
            .insert(format!("{book}#6#u00:core"));

        let mut trace = WorldCompilerTurnTrace::default();
        execute_router_one_hop_lookups(
            &service,
            &req,
            &mut plan,
            &mut state,
            &book_names,
            &book_scope_by_name,
            &query_signals,
            &mut trace,
        )
        .await
        .expect("1-hop lookup succeeds");

        // Total newly added units must be strictly capped at MAX_ROUTER_LOOKUP_ADDED_UNITS (6).
        let newly_added: Vec<&String> = plan
            .selected_world_facts
            .iter()
            .filter(|id| *id != &u1_unit.unit_id)
            .collect();
        assert_eq!(newly_added.len(), MAX_ROUTER_LOOKUP_ADDED_UNITS);
        assert_eq!(
            plan.need_verbatim_spans.len(),
            MAX_ROUTER_LOOKUP_ADDED_UNITS
        );

        // Forbidden entries (uid 2 exclusivity conflict, uid 3 stale ir_version, uid 4 guarded
        // predicate, uid 5 non-foreground audience, uid 6 router-rejected) must never be added.
        for forbidden_uid in 2..=6 {
            let fid = format!("{book}#{forbidden_uid}#u00:core");
            assert!(
                !plan.selected_world_facts.contains(&fid),
                "forbidden unit {fid} must not be admitted"
            );
        }
        // Newly hydrated units must be registered in `candidates_by_id`, `unit_ids_by_entry`,
        // and `fg_entries`.
        for added_id in &newly_added {
            let cand = state
                .candidates_by_id
                .get(*added_id)
                .expect("registered in candidates_by_id");
            let key = (cand.unit.book_name.clone(), cand.unit.uid);
            assert!(state.fg_entries.contains_key(&key));
            assert!(
                state
                    .unit_ids_by_entry
                    .get(&key)
                    .is_some_and(|ids| ids.contains(*added_id))
            );
        }
    }

    #[tokio::test]
    async fn p1_02_evaluate_router_lookup_unit_candidate_matches_regular_ambiguity_quarantine() {
        let book = "歧义同步书";
        let info_repo = Arc::new(StubWorldInfoRepo::default());
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());

        let anchor_entry = make_entry(
            book,
            1,
            "凯尔希档案",
            &["凯尔希"],
            "凯尔希在庭院检阅医疗档案，记录了关于某位神秘剑客的残缺线索。",
            false,
            false,
        );
        // Single-char ambiguous key `"风"` with an unrelated disambiguation hint `"青岚剑宗"`.
        let ambiguous_entry = make_entry(
            book,
            99,
            "孤风剑客",
            &["风"],
            "风是隐居在青岚剑宗深谷中的无名剑客，绝技名为孤风断云剑「AMBIG_WIND_LEAK_99」。",
            false,
            false,
        );
        info_repo
            .put_book(book, 1, vec![anchor_entry.clone(), ambiguous_entry.clone()])
            .await;

        let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
        service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    force_recompile: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .expect("compile succeeds");

        let amb_unit = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 99)])
            .await
            .unwrap()
            .into_iter()
            .next()
            .expect("ambiguous unit exists");
        let amb_rec = compiler_repo
            .list_compiled_entries_for_keys(&[(book.to_string(), 99)])
            .await
            .unwrap()
            .into_iter()
            .next()
            .expect("ambiguous entry record exists");
        let amb_header = WorldEntryHeader::from_entry(&ambiguous_entry);

        // User mentions everyday `"风"` (`今天的风真大`), without any corroborating hint.
        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "今天的风真大，我和凯尔希在庭院喝茶闲聊。".to_string(),
            token_budget: 2000,
            ..Default::default()
        };
        let query_signals = signals::build_query_signals(&req);
        let book_names = vec![book.to_string()];
        let book_scope_by_name = HashMap::from([(book.to_string(), WorldBookScope::Character)]);

        // Path A: regular retrieval produces a quarantined CandidateEval in `state.candidates_by_id`.
        let mut reg_trace = WorldCompilerTurnTrace::default();
        let mut regular_state = retrieve_and_score_candidates(
            &service,
            &req,
            &book_names,
            &book_scope_by_name,
            &query_signals,
            2000,
            false,
            &mut reg_trace,
        )
        .await
        .unwrap()
        .expect("regular retrieval returns state");

        let regular_eval = regular_state
            .candidates_by_id
            .get(&amb_unit.unit_id)
            .expect("small-corpus regular retrieval evaluates uid 99")
            .clone();
        assert!(regular_eval.is_quarantined_ambiguous());
        let regular_admissible =
            is_candidate_admissible(&regular_eval, &regular_state.focused_sensory_books);
        assert!(regular_admissible.is_err());

        // Path B: Router 1-hop lookup when uid 99 IS already loaded in `candidates_by_id`.
        let anchor_unit_id = regular_state
            .unit_ids_by_entry
            .get(&(book.to_string(), 1))
            .unwrap()[0]
            .clone();
        let mut loaded_plan = ReconstructionPlan {
            selected_world_facts: vec![anchor_unit_id.clone()],
            lookup_queries: vec!["孤风断云剑".to_string()],
            ..Default::default()
        };
        let mut loaded_trace = WorldCompilerTurnTrace::default();
        execute_router_one_hop_lookups(
            &service,
            &req,
            &mut loaded_plan,
            &mut regular_state,
            &book_names,
            &book_scope_by_name,
            &query_signals,
            &mut loaded_trace,
        )
        .await
        .unwrap();
        assert!(
            !loaded_plan.selected_world_facts.contains(&amb_unit.unit_id)
                && !loaded_plan.selected_characters.contains(&amb_unit.unit_id)
                && !loaded_plan.selected_skills.contains(&amb_unit.unit_id)
                && !loaded_plan.selected_references.contains(&amb_unit.unit_id),
            "loaded Router 1-hop lookup must block quarantined ambiguous candidate"
        );

        // Path C: Simulate unloaded coarse-prefilter state (uid 99 absent from `candidates_by_id`,
        // `fg_entries`, `entry_specific_keys`, and `entry_ambiguous_keys`).
        let mut unloaded_state = regular_state;
        unloaded_state.candidates_by_id.remove(&amb_unit.unit_id);
        unloaded_state
            .unit_ids_by_entry
            .remove(&(book.to_string(), 99));
        unloaded_state.fg_entries.remove(&(book.to_string(), 99));
        unloaded_state
            .entry_specific_keys
            .remove(&(book.to_string(), 99));
        unloaded_state
            .entry_ambiguous_keys
            .remove(&(book.to_string(), 99));

        let unloaded_eval = evaluate_router_lookup_unit_candidate(
            &amb_unit,
            &amb_rec,
            &amb_header,
            &unloaded_state,
            &query_signals,
        );
        assert_eq!(
            unloaded_eval.is_quarantined_ambiguous(),
            regular_eval.is_quarantined_ambiguous(),
            "unloaded Router lookup must produce 100% identical is_quarantined_ambiguous()"
        );
        assert_eq!(
            is_candidate_admissible(&unloaded_eval, &unloaded_state.focused_sensory_books),
            regular_admissible,
            "unloaded Router lookup must produce 100% identical is_candidate_admissible()"
        );

        let mut unloaded_plan = ReconstructionPlan {
            selected_world_facts: vec![anchor_unit_id],
            lookup_queries: vec!["孤风断云剑".to_string()],
            ..Default::default()
        };
        let mut unloaded_trace = WorldCompilerTurnTrace::default();
        execute_router_one_hop_lookups(
            &service,
            &req,
            &mut unloaded_plan,
            &mut unloaded_state,
            &book_names,
            &book_scope_by_name,
            &query_signals,
            &mut unloaded_trace,
        )
        .await
        .unwrap();
        assert!(
            !unloaded_plan
                .selected_world_facts
                .contains(&amb_unit.unit_id)
                && !unloaded_plan
                    .selected_characters
                    .contains(&amb_unit.unit_id)
                && !unloaded_plan.selected_skills.contains(&amb_unit.unit_id)
                && !unloaded_plan
                    .selected_references
                    .contains(&amb_unit.unit_id),
            "unloaded Router 1-hop lookup must NEVER bypass ambiguity quarantine"
        );
        assert!(
            !unloaded_state
                .candidates_by_id
                .contains_key(&amb_unit.unit_id),
            "rejected unloaded candidate must not be inserted into candidates_by_id"
        );
        assert!(
            unloaded_trace
                .diagnostics
                .iter()
                .any(|d| d.contains("ambiguous_key_quarantine_enforced")),
            "expected quarantine diagnostic for rejected unloaded lookup: {:?}",
            unloaded_trace.diagnostics
        );
    }

    #[tokio::test]
    async fn agent_hybrid_search_falls_back_to_fts_on_batch_embed_error_and_releases_fg_guard() {
        use crate::services::world_compiler_service::EmbeddingService;
        use crate::services::world_compiler_service::offline_compiler::{
            compute_unit_vector_hash, unit_vector_collection_id,
        };
        use std::sync::atomic::Ordering;
        use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
        use tt_domain::models::secret::Secrets;
        use tt_ports::repositories::secret_repository::SecretRepository;
        use tt_ports::repositories::vector_repository::{
            LocalEmbeddingRepository, LocalEmbeddingRequest, RemoteEmbeddingBatch,
            RemoteEmbeddingCatalog, RemoteEmbeddingRepository, RemoteEmbeddingRequest, VectorMatch,
            VectorRecord, VectorRepository, VectorScope,
        };

        struct DummyRemoteEmbed;
        #[async_trait]
        impl RemoteEmbeddingRepository for DummyRemoteEmbed {
            async fn embed(
                &self,
                _req: RemoteEmbeddingRequest,
            ) -> Result<RemoteEmbeddingBatch, DomainError> {
                Err(DomainError::InternalError("unused".into()))
            }
            async fn list_models(
                &self,
                _catalog: RemoteEmbeddingCatalog,
            ) -> Result<Vec<serde_json::Value>, DomainError> {
                Ok(Vec::new())
            }
        }

        struct DummySecrets;
        #[async_trait]
        impl SecretRepository for DummySecrets {
            async fn save(&self, _secrets: &Secrets) -> Result<(), DomainError> {
                Ok(())
            }
            async fn load(&self) -> Result<Secrets, DomainError> {
                Ok(Secrets::default())
            }
            async fn write_secret(
                &self,
                _key: &str,
                _value: &str,
                _label: &str,
            ) -> Result<String, DomainError> {
                Ok(String::new())
            }
            async fn read_secret(
                &self,
                _key: &str,
                _id: Option<&str>,
            ) -> Result<Option<String>, DomainError> {
                Ok(None)
            }
            async fn delete_secret(
                &self,
                _key: &str,
                _id: Option<&str>,
            ) -> Result<(), DomainError> {
                Ok(())
            }
            async fn rotate_secret(&self, _key: &str, _id: &str) -> Result<(), DomainError> {
                Ok(())
            }
            async fn rename_secret(
                &self,
                _key: &str,
                _id: &str,
                _label: &str,
            ) -> Result<(), DomainError> {
                Ok(())
            }
        }

        struct IndexedStubVectorRepo {
            collection_id: String,
            hash: i64,
        }
        #[async_trait]
        impl VectorRepository for IndexedStubVectorRepo {
            async fn list_hashes(&self, scope: &VectorScope) -> Result<Vec<i64>, DomainError> {
                if scope.collection_id == self.collection_id {
                    Ok(vec![self.hash])
                } else {
                    Ok(Vec::new())
                }
            }
            async fn upsert(
                &self,
                _scope: &VectorScope,
                _records: Vec<VectorRecord>,
            ) -> Result<(), DomainError> {
                Ok(())
            }
            async fn delete_hashes(
                &self,
                _scope: &VectorScope,
                _hashes: &[i64],
            ) -> Result<(), DomainError> {
                Ok(())
            }
            async fn query(
                &self,
                _scope: &VectorScope,
                _embedding: Vec<f32>,
                _limit: usize,
            ) -> Result<Vec<VectorMatch>, DomainError> {
                Ok(Vec::new())
            }
            async fn purge_collection(&self, _collection_id: &str) -> Result<(), DomainError> {
                Ok(())
            }
            async fn purge_all(&self) -> Result<(), DomainError> {
                Ok(())
            }
        }

        struct BrokenOrHangingLocalEmbed {
            hang: bool,
            entered: Arc<tokio::sync::Notify>,
        }
        #[async_trait]
        impl LocalEmbeddingRepository for BrokenOrHangingLocalEmbed {
            async fn embed(
                &self,
                _req: LocalEmbeddingRequest,
            ) -> Result<Vec<Vec<f32>>, DomainError> {
                self.entered.notify_one();
                if self.hang {
                    std::future::pending::<()>().await;
                }
                // Return one empty vector to fail EmbeddingService::normalize_embeddings for the whole batch.
                Ok(vec![Vec::new()])
            }
        }

        let book = "BatchFallbackBook";
        let mut entry = WorldEntry::new_default(book, 1, 0);
        entry.comment = "汐钟议会档案".to_string();
        entry.content = "汐钟议会掌管潮汐水闸与海港税契。".to_string();
        entry.keys = vec!["汐钟议会".to_string()];
        let header = WorldEntryHeader::from_entry(&entry);
        let unit = CompiledUnit {
            unit_id: format!("{book}#1#u00:core"),
            book_name: book.to_string(),
            uid: 1,
            content_sha256: header.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: "core".to_string(),
            domain_slot: "entity:core".to_string(),
            exclusive_group: String::new(),
            title: "汐钟议会档案".to_string(),
            compact_text: "汐钟议会掌管潮汐水闸与海港税契。".to_string(),
            activation_condition: String::new(),
            termination_condition: String::new(),
            trigger_intents: Vec::new(),
            byte_start: 0,
            byte_end: 42,
            token_count: 20,
            requires_runtime_eval: false,
        };
        let unit_hash = compute_unit_vector_hash(&unit, &header);

        let wi_repo = Arc::new(StubWorldInfoRepo::default());
        wi_repo.put_book(book, 1, vec![entry]).await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
        compiler_repo
            .units
            .lock()
            .await
            .insert(unit.unit_id.clone(), unit.clone());

        let ios_policy =
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap();
        let vector_repo: Arc<dyn VectorRepository> = Arc::new(IndexedStubVectorRepo {
            collection_id: unit_vector_collection_id(book),
            hash: unit_hash,
        });
        let book_names = vec![book.to_string()];
        let book_scope_by_name = HashMap::from([(book.to_string(), WorldBookScope::Character)]);
        let header_by_key = HashMap::from([((book.to_string(), 1), header.clone())]);
        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "汐钟议会".to_string(),
            ..Default::default()
        };
        let exclusivity_index =
            retrieval::AuthoritativeExclusivityIndex::from_raw_units(&[], &header_by_key);
        let state = IndexedRetrievalState {
            manifests: Vec::new(),
            use_coarse_prefilter: true,
            native_ctx: NativeActivationContext::from_request(&req),
            live_headers: header_by_key.values().cloned().collect(),
            header_by_key,
            book_scope_by_name: book_scope_by_name.clone(),
            ineligible_entries: HashSet::new(),
            mandatory_active_entries: HashSet::new(),
            contract_referenced_entries: HashSet::new(),
            selective_passed_entries: HashSet::new(),
            focused_sensory_books: HashSet::new(),
            broadly_focused_sensory_books: HashSet::new(),
            matched_sensory_keys_by_book: HashMap::new(),
            corpus_df: HashMap::new(),
            total_fg_entries: 0,
            entry_total_tokens_by_key: HashMap::new(),
            anchor_lowers: Vec::new(),
            fg_entries: HashMap::new(),
            raw_fg_units: vec![unit.clone()],
            raw_units_by_entry: HashMap::new(),
            exclusivity_index,
            entry_specific_keys: HashMap::new(),
            entry_ambiguous_keys: HashMap::new(),
            fts_scores: HashMap::new(),
            vector_hits: HashMap::new(),
            unit_vector_hits: HashMap::new(),
            exact_key_ranks: HashMap::new(),
            fts_unit_ranks: HashMap::new(),
            active_term_idf: retrieval::ActiveCorpusTermIdf::default(),
            candidates_by_id: HashMap::new(),
            unit_ids_by_entry: HashMap::new(),
            candidate_slate: Vec::new(),
            outgoing_triple_targets_by_entry: HashMap::new(),
            max_raw_vector_score: 0.0,
            max_active_turn_raw_vector_score: 0.0,
            compiled_aliases: Vec::new(),
            turn_offers: Vec::new(),
            closure_added_entries: HashSet::new(),
            closure_truncated: false,
            uncertain_dependency_hints: Vec::new(),
            resolved_closure_mentions: HashMap::new(),
            suppressed_closure_mentions: HashSet::new(),
        };

        // 1) Batch embed fails -> vector recall fails closed, FTS5 still recalls the matching unit.
        let broken_embed = Arc::new(EmbeddingService::new(
            Arc::new(DummyRemoteEmbed),
            Arc::new(BrokenOrHangingLocalEmbed {
                hang: false,
                entered: Arc::new(tokio::sync::Notify::new()),
            }),
            Arc::new(DummySecrets),
            ios_policy.clone(),
        ));
        let svc_err = WorldCompilerService::new(wi_repo.clone(), compiler_repo.clone())
            .with_vector_recall(vector_repo.clone(), broken_embed);
        let mut diags = Vec::new();
        let hits = search_hybrid_units_for_agent(
            &svc_err,
            &["汐钟议会".to_string(), "灰帆互助会".to_string()],
            &book_names,
            &book_scope_by_name,
            &state,
            LocalEmbeddingModel::default(),
            8,
            0.35,
            8,
            &mut diags,
        )
        .await;
        assert!(
            hits.iter()
                .any(|h| h.unit.unit_id == unit.unit_id && h.via_fts && !h.via_vector),
            "FTS5 must still recall matching unit when batch vector embedding fails; hits={hits:?}"
        );
        assert!(
            diags
                .iter()
                .any(|d| d.contains("planner vector_embed_error:")),
            "expected vector_embed_error diagnostic, got {diags:?}"
        );
        assert_eq!(
            svc_err.active_foreground_queries.load(Ordering::Acquire),
            0,
            "foreground query counter must return to 0 after failed batch embed"
        );

        // 2) Batch embed cancelled via timeout -> ForegroundQueryGuard drops and counter returns to 0.
        let entered = Arc::new(tokio::sync::Notify::new());
        let hanging_embed = Arc::new(EmbeddingService::new(
            Arc::new(DummyRemoteEmbed),
            Arc::new(BrokenOrHangingLocalEmbed {
                hang: true,
                entered: Arc::clone(&entered),
            }),
            Arc::new(DummySecrets),
            ios_policy,
        ));
        let svc_cancel = WorldCompilerService::new(wi_repo, compiler_repo)
            .with_vector_recall(vector_repo, hanging_embed);
        let mut cancel_diags = Vec::new();
        {
            let cancel_queries = vec!["汐钟议会".to_string(), "灰帆互助会".to_string()];
            let search_fut = search_hybrid_units_for_agent(
                &svc_cancel,
                &cancel_queries,
                &book_names,
                &book_scope_by_name,
                &state,
                LocalEmbeddingModel::default(),
                8,
                0.35,
                8,
                &mut cancel_diags,
            );
            tokio::pin!(search_fut);
            let entered_notified = entered.notified();
            tokio::pin!(entered_notified);
            tokio::select! {
                _ = &mut search_fut => panic!("hanging batch embed unexpectedly completed"),
                _ = &mut entered_notified => {}
            }
            assert_eq!(
                svc_cancel.active_foreground_queries.load(Ordering::Acquire),
                1,
                "foreground query counter must be 1 while batch embed is in flight"
            );
        }
        assert_eq!(
            svc_cancel.active_foreground_queries.load(Ordering::Acquire),
            0,
            "foreground query counter must return to 0 when batch embed future is dropped/cancelled"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn agent_hybrid_search_runs_batch_vector_and_multi_query_fts_concurrently() {
        use crate::services::world_compiler_service::EmbeddingService;
        use crate::services::world_compiler_service::offline_compiler::{
            compute_unit_vector_hash, unit_vector_collection_id,
        };
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
        use tt_domain::models::secret::Secrets;
        use tt_ports::repositories::secret_repository::SecretRepository;
        use tt_ports::repositories::vector_repository::{
            LocalEmbeddingRepository, LocalEmbeddingRequest, RemoteEmbeddingBatch,
            RemoteEmbeddingCatalog, RemoteEmbeddingRepository, RemoteEmbeddingRequest, VectorMatch,
            VectorMetadata, VectorRecord, VectorRepository, VectorScope,
        };

        struct DummyRemoteEmbed;
        #[async_trait]
        impl RemoteEmbeddingRepository for DummyRemoteEmbed {
            async fn embed(
                &self,
                _req: RemoteEmbeddingRequest,
            ) -> Result<RemoteEmbeddingBatch, DomainError> {
                Err(DomainError::InternalError("unused".into()))
            }
            async fn list_models(
                &self,
                _catalog: RemoteEmbeddingCatalog,
            ) -> Result<Vec<serde_json::Value>, DomainError> {
                Ok(Vec::new())
            }
        }

        struct DummySecrets;
        #[async_trait]
        impl SecretRepository for DummySecrets {
            async fn save(&self, _secrets: &Secrets) -> Result<(), DomainError> {
                Ok(())
            }
            async fn load(&self) -> Result<Secrets, DomainError> {
                Ok(Secrets::default())
            }
            async fn write_secret(
                &self,
                _key: &str,
                _value: &str,
                _label: &str,
            ) -> Result<String, DomainError> {
                Ok(String::new())
            }
            async fn read_secret(
                &self,
                _key: &str,
                _id: Option<&str>,
            ) -> Result<Option<String>, DomainError> {
                Ok(None)
            }
            async fn delete_secret(
                &self,
                _key: &str,
                _id: Option<&str>,
            ) -> Result<(), DomainError> {
                Ok(())
            }
            async fn rotate_secret(&self, _key: &str, _id: &str) -> Result<(), DomainError> {
                Ok(())
            }
            async fn rename_secret(
                &self,
                _key: &str,
                _id: &str,
                _label: &str,
            ) -> Result<(), DomainError> {
                Ok(())
            }
        }

        struct DelayedBatchLocalEmbed {
            delay: Duration,
        }
        #[async_trait]
        impl LocalEmbeddingRepository for DelayedBatchLocalEmbed {
            async fn embed(
                &self,
                req: LocalEmbeddingRequest,
            ) -> Result<Vec<Vec<f32>>, DomainError> {
                tokio::time::sleep(self.delay).await;
                Ok(req.texts.iter().map(|_| vec![1.0, 0.0]).collect())
            }
        }

        struct IndexedUnitVectorRepo {
            collection_id: String,
            unit_hash: i64,
            unit_id: String,
        }
        #[async_trait]
        impl VectorRepository for IndexedUnitVectorRepo {
            async fn list_hashes(&self, scope: &VectorScope) -> Result<Vec<i64>, DomainError> {
                if scope.collection_id == self.collection_id {
                    Ok(vec![self.unit_hash])
                } else {
                    Ok(Vec::new())
                }
            }
            async fn upsert(
                &self,
                _scope: &VectorScope,
                _records: Vec<VectorRecord>,
            ) -> Result<(), DomainError> {
                Ok(())
            }
            async fn delete_hashes(
                &self,
                _scope: &VectorScope,
                _hashes: &[i64],
            ) -> Result<(), DomainError> {
                Ok(())
            }
            async fn query(
                &self,
                scope: &VectorScope,
                _embedding: Vec<f32>,
                _limit: usize,
            ) -> Result<Vec<VectorMatch>, DomainError> {
                if scope.collection_id == self.collection_id {
                    Ok(vec![VectorMatch {
                        metadata: VectorMetadata {
                            hash: self.unit_hash,
                            text: self.unit_id.clone(),
                            index: 1,
                        },
                        score: 0.91,
                    }])
                } else {
                    Ok(Vec::new())
                }
            }
            async fn purge_collection(&self, _collection_id: &str) -> Result<(), DomainError> {
                Ok(())
            }
            async fn purge_all(&self) -> Result<(), DomainError> {
                Ok(())
            }
        }

        let book = "ConcurrentHybridBook";
        let mut entry = WorldEntry::new_default(book, 1, 0);
        entry.comment = "汐钟议会档案".to_string();
        entry.content = "汐钟议会掌管潮汐水闸与海港税契。".to_string();
        entry.keys = vec!["汐钟议会".to_string()];
        let header = WorldEntryHeader::from_entry(&entry);
        let unit = CompiledUnit {
            unit_id: format!("{book}#1#u00:core"),
            book_name: book.to_string(),
            uid: 1,
            content_sha256: header.content_sha256.clone(),
            unit_kind: UnitKind::EntityFacet,
            facet: "core".to_string(),
            domain_slot: "entity:core".to_string(),
            exclusive_group: String::new(),
            title: "汐钟议会档案".to_string(),
            compact_text: "汐钟议会掌管潮汐水闸与海港税契。".to_string(),
            activation_condition: String::new(),
            termination_condition: String::new(),
            trigger_intents: Vec::new(),
            byte_start: 0,
            byte_end: 42,
            token_count: 20,
            requires_runtime_eval: false,
        };
        let unit_hash = compute_unit_vector_hash(&unit, &header);

        let wi_repo = Arc::new(StubWorldInfoRepo::default());
        wi_repo.put_book(book, 1, vec![entry]).await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo {
            fts_delay: Duration::from_millis(500),
            ..Default::default()
        });
        compiler_repo
            .units
            .lock()
            .await
            .insert(unit.unit_id.clone(), unit.clone());

        let ios_policy =
            resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None).unwrap();
        let vector_repo: Arc<dyn VectorRepository> = Arc::new(IndexedUnitVectorRepo {
            collection_id: unit_vector_collection_id(book),
            unit_hash,
            unit_id: unit.unit_id.clone(),
        });
        let embed_service = Arc::new(EmbeddingService::new(
            Arc::new(DummyRemoteEmbed),
            Arc::new(DelayedBatchLocalEmbed {
                delay: Duration::from_millis(500),
            }),
            Arc::new(DummySecrets),
            ios_policy,
        ));
        let svc = WorldCompilerService::new(wi_repo, compiler_repo)
            .with_vector_recall(vector_repo, embed_service);

        let book_names = vec![book.to_string()];
        let book_scope_by_name = HashMap::from([(book.to_string(), WorldBookScope::Character)]);
        let header_by_key = HashMap::from([((book.to_string(), 1), header.clone())]);
        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "汐钟议会".to_string(),
            ..Default::default()
        };
        let exclusivity_index =
            retrieval::AuthoritativeExclusivityIndex::from_raw_units(&[], &header_by_key);
        let state = IndexedRetrievalState {
            manifests: Vec::new(),
            use_coarse_prefilter: true,
            native_ctx: NativeActivationContext::from_request(&req),
            live_headers: header_by_key.values().cloned().collect(),
            header_by_key,
            book_scope_by_name: book_scope_by_name.clone(),
            ineligible_entries: HashSet::new(),
            mandatory_active_entries: HashSet::new(),
            contract_referenced_entries: HashSet::new(),
            selective_passed_entries: HashSet::new(),
            focused_sensory_books: HashSet::new(),
            broadly_focused_sensory_books: HashSet::new(),
            matched_sensory_keys_by_book: HashMap::new(),
            corpus_df: HashMap::new(),
            total_fg_entries: 0,
            entry_total_tokens_by_key: HashMap::new(),
            anchor_lowers: Vec::new(),
            fg_entries: HashMap::new(),
            raw_fg_units: vec![unit.clone()],
            raw_units_by_entry: HashMap::new(),
            exclusivity_index,
            entry_specific_keys: HashMap::new(),
            entry_ambiguous_keys: HashMap::new(),
            fts_scores: HashMap::new(),
            vector_hits: HashMap::new(),
            unit_vector_hits: HashMap::new(),
            exact_key_ranks: HashMap::new(),
            fts_unit_ranks: HashMap::new(),
            active_term_idf: retrieval::ActiveCorpusTermIdf::default(),
            candidates_by_id: HashMap::new(),
            unit_ids_by_entry: HashMap::new(),
            candidate_slate: Vec::new(),
            outgoing_triple_targets_by_entry: HashMap::new(),
            max_raw_vector_score: 0.0,
            max_active_turn_raw_vector_score: 0.0,
            compiled_aliases: Vec::new(),
            turn_offers: Vec::new(),
            closure_added_entries: HashSet::new(),
            closure_truncated: false,
            uncertain_dependency_hints: Vec::new(),
            resolved_closure_mentions: HashMap::new(),
            suppressed_closure_mentions: HashSet::new(),
        };

        let queries = vec![
            "汐钟议会".to_string(),
            "海港税契".to_string(),
            "潮汐水闸".to_string(),
            "议会档案".to_string(),
        ];
        let mut diags = Vec::new();
        let start = tokio::time::Instant::now();
        let hits = search_hybrid_units_for_agent(
            &svc,
            &queries,
            &book_names,
            &book_scope_by_name,
            &state,
            LocalEmbeddingModel::default(),
            8,
            0.35,
            8,
            &mut diags,
        )
        .await;
        let elapsed = start.elapsed();

        // Serial would take 500ms (batch embed) + 4 * 2 * 500ms (compact+source FTS) = 4,500ms.
        // Concurrent batch vector + 4-way parallel dual FTS completes in ~500ms.
        assert!(
            elapsed < Duration::from_millis(900),
            "expected batch vector + 4-way dual FTS to overlap concurrently (<900ms), got {elapsed:?}"
        );
        assert!(
            hits.iter()
                .any(|h| h.unit.unit_id == unit.unit_id && h.via_fts && h.via_vector),
            "expected merged hit with both FTS and vector evidence, got {hits:?}"
        );
        assert_eq!(
            svc.active_foreground_queries.load(Ordering::Acquire),
            0,
            "foreground query guard must release back to 0"
        );
    }
}
