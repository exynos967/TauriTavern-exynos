use std::collections::{HashMap, HashSet};

use crate::errors::ApplicationError;
use crate::services::prompt_template_service::TemplateSessionCheckpoint;
use crate::services::regex_service::RegexService;
use tt_contracts::context_compiler::CompilationMode;
use tt_contracts::observability::{
    WorldInfoInjectedLevel, WorldInfoPoolBudgetBreakdownDto, WorldInfoRecallSource,
    WorldInfoRetrievalEntryTraceDto, WorldInfoRetrievalTraceDto,
};
use tt_domain::macro_engine::MacroEngine;
use tt_domain::models::chat_state::TimedWorldInfoState;
use tt_domain::models::regex_script::{RegexExecutionOptions, RegexPlacement};
use tt_domain::models::world_info::distill::SHORT_ENTRY_TOKEN_THRESHOLD;
use tt_domain::models::world_info::matcher::{
    GreenLightCandidate, GreenLightHitReason, compute_next_timed_state_for_refs,
    evaluate_green_light,
};
use tt_domain::models::world_info::{WorldBookScope, WorldEntry, WorldInfoInsertionStrategy};
use tt_ports::repositories::world_info_repository::WorldEntryHeader;

use super::WorldInfoEngineService;
use super::helpers::{
    TraceEntryInput, build_l0_catalog, build_recent_query_text, build_trace_entry,
    entry_budget_cap, is_local_scope, map_trace_strategy, push_unique_source, record_outlet,
    render_entry_text_tracked, scope_priority, sort_ephemeral_dynamic_entries,
    sort_static_constant_entries,
};
use super::types::{
    AGENT_LONG_L2_MAX_ENTRIES, DYNAMIC_FLOOR_SHARE_PCT, GLOBAL_DYNAMIC_SHARE_PCT,
    InjectedWorldEntry, LOCAL_PRIORITY_FLOOR_PCT, RRF_K, SAFETY_CONTEXT_CAP_RATIO,
    WorldInfoActivationRequest, WorldInfoActivationResult, WorldInfoRenderContext,
};

struct DynamicCandidate {
    idx: usize,
    tier: &'static str,
    tier_rank: u8,
    fused_score: f32,
}

struct RenderedCandidate {
    rendered: String,
    accessed_volatile_state: bool,
    checkpoint: Option<TemplateSessionCheckpoint>,
    pre_rendered: bool,
}

#[derive(Clone, Copy)]
enum BudgetPool {
    LocalConstant,
    GlobalConstant,
    VolatileConstant,
    LocalDynamic,
    GlobalDynamic,
    Outlet,
}

#[derive(Default)]
struct BudgetLedger {
    effective_budget: usize,
    safety_ceiling: usize,
    used_tokens: usize,
    non_exempt_used_tokens: usize,
    local_constant_tokens: usize,
    global_constant_tokens: usize,
    volatile_constant_tokens: usize,
    local_dynamic_tokens: usize,
    global_dynamic_tokens: usize,
    outlet_tokens: usize,
    global_constant_ceiling: Option<usize>,
    admitted_count: usize,
    dropped_count: usize,
    ejs_rollback_count: usize,
    global_dynamic_used: usize,
    agent_l2_quota: usize,
    agent_long_l2_used: usize,
    agent_long_l2_count: usize,
    static_constant_entries: Vec<InjectedWorldEntry>,
    ephemeral_dynamic_entries: Vec<InjectedWorldEntry>,
    outlets: HashMap<String, String>,
    activated_refs: HashSet<String>,
    trace_entries: Vec<WorldInfoRetrievalEntryTraceDto>,
}

impl BudgetLedger {
    /// Checks whether an entry with `tokens` fits within its applicable budget ceiling.
    /// Ordinary entries (`ignore_budget == false`) are bounded by `effective_budget` against
    /// `non_exempt_used_tokens` (so `ignore_budget == true` entries do not starve ordinary
    /// entries) and still respect the overall `safety_ceiling`. Exempt entries
    /// (`ignore_budget == true`) relax up to `safety_ceiling.max(effective_budget)` against
    /// total `used_tokens`.
    fn check_entry_budget(&self, ignore_budget: bool, tokens: usize) -> (bool, &'static str) {
        let (budget_cap, drop_reason) =
            entry_budget_cap(ignore_budget, self.effective_budget, self.safety_ceiling);
        if ignore_budget {
            (
                self.used_tokens.saturating_add(tokens) <= budget_cap,
                drop_reason,
            )
        } else if self.non_exempt_used_tokens.saturating_add(tokens) > budget_cap {
            (false, drop_reason)
        } else {
            let safety_cap = self.safety_ceiling.max(self.effective_budget);
            if self.used_tokens.saturating_add(tokens) > safety_cap {
                (false, "safety_ceiling_exceeded")
            } else {
                (true, drop_reason)
            }
        }
    }

    fn remaining_ordinary_budget(
        &self,
        total_wi_budget: usize,
        remaining_context_tokens: usize,
    ) -> usize {
        let remaining_wi_budget = total_wi_budget.saturating_sub(self.non_exempt_used_tokens);
        let safety_cap = self.safety_ceiling.max(total_wi_budget);
        let remaining_safety_budget = safety_cap.saturating_sub(self.used_tokens);
        remaining_wi_budget
            .min(remaining_safety_budget)
            .min(remaining_context_tokens)
    }

    fn record_admitted_tokens(&mut self, pool: BudgetPool, tokens: usize, ignore_budget: bool) {
        self.used_tokens += tokens;
        if !ignore_budget {
            self.non_exempt_used_tokens += tokens;
        }
        self.admitted_count += 1;
        match pool {
            BudgetPool::LocalConstant => self.local_constant_tokens += tokens,
            BudgetPool::GlobalConstant => self.global_constant_tokens += tokens,
            BudgetPool::VolatileConstant => self.volatile_constant_tokens += tokens,
            BudgetPool::LocalDynamic => self.local_dynamic_tokens += tokens,
            BudgetPool::GlobalDynamic => self.global_dynamic_tokens += tokens,
            BudgetPool::Outlet => self.outlet_tokens += tokens,
        }
    }

    fn push_trace_entry(&mut self, entry: WorldInfoRetrievalEntryTraceDto) {
        if entry.injected_level == WorldInfoInjectedLevel::Dropped {
            self.dropped_count += 1;
        }
        if entry.ejs_rolled_back {
            self.ejs_rollback_count += 1;
        }
        self.trace_entries.push(entry);
    }
}

/// Staged WorldInfo compilation session unifying `activate_for_context` and `ContextCompilerService`:
/// - Stage 0 (`begin_activation`): deterministic recall, optional hybrid recall (Agent), and
///   pre-preset `position == 7` outlet resolution.
/// - Stage 1 (`admit_static_stage`): runs inside `StaticPrefix` AFTER Preset/Character/Persona so
///   constant entries observe Preset init variables and volatile constants isolate into `EphemeralTail`.
/// - Stage 2 (`admit_dynamic_stage`): runs inside `EphemeralTail` AFTER `StaticPrefix` is frozen and
///   History/`in_chat` have evaluated, making it impossible for dynamic entries to bust `StaticPrefix`.
/// - Stage 3 (`finalize`): book-locality layout and `next_timed_state` derived strictly from
///   actually admitted non-empty entries.
pub(crate) struct WorldInfoActivationSession {
    compilation_mode: CompilationMode,
    strategy: WorldInfoInsertionStrategy,
    tokenizer_model: String,
    prev_timed_state: TimedWorldInfoState,
    candidates: Vec<GreenLightCandidate>,
    compiler_metadata_candidates: Vec<GreenLightCandidate>,
    sources_by_idx: HashMap<usize, Vec<WorldInfoRecallSource>>,
    raw_score_by_idx: HashMap<usize, f32>,
    outlet_constants: Vec<usize>,
    outlet_dynamic: Vec<DynamicCandidate>,
    local_constants: Vec<usize>,
    global_constants: Vec<usize>,
    evenly_constants: Vec<usize>,
    local_dynamic: Vec<DynamicCandidate>,
    global_dynamic: Vec<DynamicCandidate>,
    evenly_dynamic: Vec<DynamicCandidate>,
    has_local_dynamic: bool,
    has_global_dynamic: bool,
    global_dynamic_pool_cap: Option<usize>,
    l0_catalog_text: String,
    l0_catalog_tokens: usize,
    diagnostics: Vec<String>,
    ledger: BudgetLedger,
    static_admitted: bool,
    dynamic_admitted: bool,
    compiler_runtime_plan:
        Option<Box<crate::services::context_compiler_service::WorldCompilerRuntimePlan>>,
}

impl WorldInfoActivationSession {
    pub(crate) fn empty(prev_timed_state: TimedWorldInfoState) -> Self {
        Self {
            compilation_mode: CompilationMode::Standard,
            strategy: WorldInfoInsertionStrategy::Evenly,
            tokenizer_model: String::new(),
            prev_timed_state,
            candidates: Vec::new(),
            compiler_metadata_candidates: Vec::new(),
            sources_by_idx: HashMap::new(),
            raw_score_by_idx: HashMap::new(),
            outlet_constants: Vec::new(),
            outlet_dynamic: Vec::new(),
            local_constants: Vec::new(),
            global_constants: Vec::new(),
            evenly_constants: Vec::new(),
            local_dynamic: Vec::new(),
            global_dynamic: Vec::new(),
            evenly_dynamic: Vec::new(),
            has_local_dynamic: false,
            has_global_dynamic: false,
            global_dynamic_pool_cap: None,
            l0_catalog_text: String::new(),
            l0_catalog_tokens: 0,
            diagnostics: Vec::new(),
            ledger: BudgetLedger::default(),
            static_admitted: true,
            dynamic_admitted: true,
            compiler_runtime_plan: None,
        }
    }

    pub(crate) fn set_compiler_runtime_plan(
        &mut self,
        plan: crate::services::context_compiler_service::WorldCompilerRuntimePlan,
    ) {
        self.compiler_runtime_plan = Some(Box::new(plan));
    }

    pub(crate) fn is_compiler_mode(&self) -> bool {
        self.compiler_runtime_plan.is_some()
    }

    pub(crate) fn take_compiler_runtime_plan(
        &mut self,
    ) -> Option<crate::services::context_compiler_service::WorldCompilerRuntimePlan> {
        self.compiler_runtime_plan.take().map(|plan| *plan)
    }

    /// Returns non-exempt (`ignore_budget == false`) WorldInfo budget tokens consumed so far
    /// (for example by pre-preset named outlets) so downstream compiler planners can deduct them
    /// from the shared WorldInfo budget without letting `ignore_budget == true` entries starve
    /// ordinary WorldInfo entries.
    pub(crate) fn consumed_budget_tokens(&self) -> usize {
        self.ledger.non_exempt_used_tokens
    }

    /// Returns the remaining ordinary WorldInfo budget available to a World Compiler scene brief,
    /// enforcing `non_exempt_used_tokens` against `total_wi_budget`, total `used_tokens` against
    /// `safety_ceiling.max(total_wi_budget)`, and `remaining_context_tokens`.
    pub(crate) fn remaining_compiler_brief_budget(
        &self,
        total_wi_budget: usize,
        remaining_context_tokens: usize,
    ) -> usize {
        self.ledger
            .remaining_ordinary_budget(total_wi_budget, remaining_context_tokens)
    }

    /// Returns canonical refs (`"worldinfo:<book>#<uid>"`) already activated so far in this
    /// session (e.g. pre-preset named outlets) so pre-compiler shortcut inject passes never
    /// double-execute already-activated entries.
    pub(crate) fn activated_refs(&self) -> &HashSet<String> {
        &self.ledger.activated_refs
    }

    /// Records enabled `[GENERATE:BEFORE]` / `[GENERATE:AFTER]` entries that were pre-executed
    /// by the WorldInfo inject pass before `WorldCompiler` runs, keeping `activated_refs` and
    /// `next_timed_state` consistent without double-counting tokens against the WorldInfo ledger.
    pub(crate) fn record_pre_executed_generate_inject_refs(&mut self, refs: &[(String, i64)]) {
        if refs.is_empty() {
            return;
        }
        let lookup_candidates = if !self.compiler_metadata_candidates.is_empty() {
            &self.compiler_metadata_candidates
        } else {
            &self.candidates
        };
        let scoped_enabled_keys: HashSet<(&str, i64)> = lookup_candidates
            .iter()
            .filter(|c| !c.entry.disabled)
            .map(|c| (c.entry.book_name.as_str(), c.entry.uid))
            .collect();
        for (book_name, uid) in refs {
            if scoped_enabled_keys.contains(&(book_name.as_str(), *uid)) {
                self.ledger
                    .activated_refs
                    .insert(format!("worldinfo:{book_name}#{uid}"));
            }
        }
    }

    pub(crate) fn record_compiler_plan_result(
        &mut self,
        admitted_entry_keys: &[(String, i64)],
        brief_tokens: usize,
        effective_token_ceiling: usize,
        diagnostics: Vec<String>,
    ) {
        self.static_admitted = true;
        self.dynamic_admitted = true;
        self.ledger.effective_budget = effective_token_ceiling;
        self.ledger.used_tokens = self.ledger.used_tokens.saturating_add(brief_tokens);
        self.ledger.non_exempt_used_tokens = self
            .ledger
            .non_exempt_used_tokens
            .saturating_add(brief_tokens);

        let use_metadata = !self.compiler_metadata_candidates.is_empty();
        let lookup_candidates = if use_metadata {
            &self.compiler_metadata_candidates
        } else {
            &self.candidates
        };
        let lookup_by_key: HashMap<(&str, i64), usize> = lookup_candidates
            .iter()
            .enumerate()
            .map(|(idx, c)| ((c.entry.book_name.as_str(), c.entry.uid), idx))
            .collect();
        let legacy_candidate_by_key: HashMap<(&str, i64), usize> = if use_metadata {
            self.candidates
                .iter()
                .enumerate()
                .map(|(idx, c)| ((c.entry.book_name.as_str(), c.entry.uid), idx))
                .collect()
        } else {
            HashMap::new()
        };

        let mut recorded_local_tokens = false;
        let mut recorded_global_tokens = false;
        let mut seen_keys = HashSet::<(&str, i64)>::new();

        for (book_name, uid) in admitted_entry_keys {
            if !seen_keys.insert((book_name.as_str(), *uid)) {
                continue;
            }
            let canonical_ref = format!("worldinfo:{book_name}#{uid}");
            if !self.ledger.activated_refs.insert(canonical_ref) {
                continue;
            }
            self.ledger.admitted_count += 1;

            if let Some(&idx) = lookup_by_key.get(&(book_name.as_str(), *uid)) {
                let cand = &lookup_candidates[idx];
                if is_local_scope(cand.scope) {
                    recorded_local_tokens = true;
                } else {
                    recorded_global_tokens = true;
                }
                let score_idx = if use_metadata {
                    legacy_candidate_by_key
                        .get(&(book_name.as_str(), *uid))
                        .copied()
                } else {
                    Some(idx)
                };
                let sources = score_idx
                    .and_then(|s_idx| self.sources_by_idx.get(&s_idx).cloned())
                    .unwrap_or_else(|| {
                        if cand.entry.constant {
                            vec![WorldInfoRecallSource::Constant]
                        } else {
                            vec![WorldInfoRecallSource::GreenLight]
                        }
                    });
                let raw_score = score_idx
                    .and_then(|s_idx| self.raw_score_by_idx.get(&s_idx).copied())
                    .unwrap_or(1.0);
                self.ledger
                    .push_trace_entry(build_trace_entry(TraceEntryInput {
                        entry: &cand.entry,
                        scope: cand.scope,
                        tier: "world_compiler",
                        sources,
                        raw_score,
                        fused_score: raw_score,
                        injected_level: WorldInfoInjectedLevel::L2,
                        tokens: 0,
                        dropped_reason: None,
                        volatile_isolated: false,
                        ejs_rolled_back: false,
                    }));
            }
        }

        if brief_tokens > 0 {
            if recorded_local_tokens || !recorded_global_tokens {
                self.ledger.local_dynamic_tokens = self
                    .ledger
                    .local_dynamic_tokens
                    .saturating_add(brief_tokens);
            } else {
                self.ledger.global_dynamic_tokens = self
                    .ledger
                    .global_dynamic_tokens
                    .saturating_add(brief_tokens);
            }
        }

        self.diagnostics.extend(diagnostics);
    }

    pub(crate) fn l0_catalog(&self) -> (&str, usize) {
        (&self.l0_catalog_text, self.l0_catalog_tokens)
    }

    pub(crate) fn static_constant_entries(&self) -> &[InjectedWorldEntry] {
        &self.ledger.static_constant_entries
    }

    pub(crate) fn ephemeral_dynamic_entries(&self) -> &[InjectedWorldEntry] {
        &self.ledger.ephemeral_dynamic_entries
    }

    pub(crate) fn finalize(mut self) -> WorldInfoActivationResult {
        sort_static_constant_entries(&mut self.ledger.static_constant_entries, self.strategy);
        sort_ephemeral_dynamic_entries(&mut self.ledger.ephemeral_dynamic_entries, self.strategy);

        // Derive `next_timed_state` strictly from entries actually admitted (non-empty and within
        // budget) so dropped/rolled-back entries never start sticky/cooldown timers (P1-6).
        let has_candidates =
            !self.compiler_metadata_candidates.is_empty() || !self.candidates.is_empty();
        let timed_candidates = if !self.compiler_metadata_candidates.is_empty() {
            &self.compiler_metadata_candidates
        } else {
            &self.candidates
        };
        let next_timed_state = if !has_candidates {
            self.prev_timed_state
        } else {
            compute_next_timed_state_for_refs(
                timed_candidates,
                &self.ledger.activated_refs,
                &self.prev_timed_state,
            )
        };

        let trace = if !has_candidates
            && self.diagnostics.is_empty()
            && self.ledger.trace_entries.is_empty()
        {
            WorldInfoRetrievalTraceDto::default()
        } else {
            WorldInfoRetrievalTraceDto {
                effective_token_budget: self.ledger.effective_budget,
                used_tokens: self.ledger.used_tokens,
                l0_tokens: self.l0_catalog_tokens,
                safety_ceiling: self.ledger.safety_ceiling,
                strategy: Some(map_trace_strategy(self.strategy)),
                pools: Some(WorldInfoPoolBudgetBreakdownDto {
                    local_constant_tokens: self.ledger.local_constant_tokens,
                    global_constant_tokens: self.ledger.global_constant_tokens,
                    volatile_constant_tokens: self.ledger.volatile_constant_tokens,
                    local_dynamic_tokens: self.ledger.local_dynamic_tokens,
                    global_dynamic_tokens: self.ledger.global_dynamic_tokens,
                    outlet_tokens: self.ledger.outlet_tokens,
                    global_constant_ceiling: self.ledger.global_constant_ceiling,
                    global_dynamic_cap: self.global_dynamic_pool_cap,
                    admitted_count: self.ledger.admitted_count,
                    dropped_count: self.ledger.dropped_count,
                    ejs_rollback_count: self.ledger.ejs_rollback_count,
                }),
                entries: self.ledger.trace_entries,
                diagnostics: self.diagnostics,
            }
        };

        WorldInfoActivationResult {
            l0_catalog_text: self.l0_catalog_text,
            l0_catalog_tokens: self.l0_catalog_tokens,
            static_constant_entries: self.ledger.static_constant_entries,
            ephemeral_dynamic_entries: self.ledger.ephemeral_dynamic_entries,
            outlets: self.ledger.outlets,
            activated_refs: self.ledger.activated_refs,
            next_timed_state,
            trace,
        }
    }
}

fn is_named_outlet(entry: &WorldEntry) -> bool {
    entry.position == 7 && !entry.outlet_name.trim().is_empty()
}

fn compute_effective_budget_and_ceiling(request: &WorldInfoActivationRequest) -> (usize, usize) {
    let pct_cap =
        ((request.context_limit as f64) * request.budget_pct.clamp(0.0, 1.0)).floor() as usize;
    let effective_budget = if request.hard_token_cap > 0 {
        pct_cap.min(request.hard_token_cap)
    } else {
        pct_cap
    };
    let safety_ceiling =
        ((request.context_limit as f64) * SAFETY_CONTEXT_CAP_RATIO).floor() as usize;
    (effective_budget, safety_ceiling)
}

fn sort_const_scoped_indices(
    list: &mut [usize],
    candidates: &[GreenLightCandidate],
    strategy: WorldInfoInsertionStrategy,
) {
    list.sort_by(|&a, &b| {
        scope_priority(candidates[a].scope, strategy)
            .cmp(&scope_priority(candidates[b].scope, strategy))
            .then_with(|| candidates[a].book_rank.cmp(&candidates[b].book_rank))
            .then_with(|| {
                candidates[b]
                    .entry
                    .display_order
                    .cmp(&candidates[a].entry.display_order)
            })
            .then_with(|| candidates[a].entry.uid.cmp(&candidates[b].entry.uid))
    });
}

fn sort_dyn_scoped_items(list: &mut [DynamicCandidate], candidates: &[GreenLightCandidate]) {
    list.sort_by(|a, b| {
        a.tier_rank
            .cmp(&b.tier_rank)
            .then_with(|| b.fused_score.total_cmp(&a.fused_score))
            .then_with(|| {
                candidates[b.idx]
                    .entry
                    .display_order
                    .cmp(&candidates[a.idx].entry.display_order)
            })
            .then_with(|| {
                candidates[a.idx]
                    .book_rank
                    .cmp(&candidates[b.idx].book_rank)
            })
            .then_with(|| {
                candidates[a.idx]
                    .entry
                    .uid
                    .cmp(&candidates[b.idx].entry.uid)
            })
    });
}

impl WorldInfoEngineService {
    // =========================================================================
    // Unified Staged WorldInfo Pipeline: Plan -> Outlets -> Static -> Dynamic
    // =========================================================================

    pub async fn activate_for_context(
        &self,
        request: &WorldInfoActivationRequest,
        macros: &MacroEngine,
    ) -> Result<WorldInfoActivationResult, ApplicationError> {
        let mut session = self.begin_activation(request, macros).await?;
        self.admit_pre_preset_outlets(&mut session, macros, None)
            .await?;
        self.admit_static_stage(&mut session, macros, None).await?;
        self.admit_dynamic_stage(&mut session, macros, None).await?;
        Ok(session.finalize())
    }

    pub(crate) async fn begin_activation(
        &self,
        request: &WorldInfoActivationRequest,
        macros: &MacroEngine,
    ) -> Result<WorldInfoActivationSession, ApplicationError> {
        if request.scoped_books.is_empty() {
            return Ok(WorldInfoActivationSession::empty(
                request.scan.timed_state.clone(),
            ));
        }

        // Load all entries across scoped books while preserving scope and book rank.
        let mut seen_books = HashSet::<String>::new();
        let mut unique_book_names = Vec::<String>::new();
        let mut candidates = Vec::<GreenLightCandidate>::new();

        for (rank, (scope, book_name)) in request.scoped_books.iter().enumerate() {
            if book_name.trim().is_empty() || !seen_books.insert(book_name.clone()) {
                continue;
            }
            unique_book_names.push(book_name.clone());
            let entries = self.world_info_repository.list_entries(book_name).await?;
            for entry in entries {
                candidates.push(GreenLightCandidate {
                    scope: *scope,
                    book_rank: rank,
                    entry,
                });
            }
        }

        if candidates.is_empty() {
            return Ok(WorldInfoActivationSession::empty(
                request.scan.timed_state.clone(),
            ));
        }

        // Only Agent mode builds the L0 catalog (Standard single-turn chat has no catalog tools,
        // so injecting up to 2,000 L0 tokens only wastes input tokens and dilutes attention).
        let (l0_catalog_text, l0_catalog_tokens) =
            if request.compilation_mode == CompilationMode::Agent {
                let enabled_entries: Vec<&WorldEntry> = candidates
                    .iter()
                    .map(|c| &c.entry)
                    .filter(|e| !e.disabled)
                    .collect();
                build_l0_catalog(&enabled_entries)
            } else {
                (String::new(), 0)
            };

        let mut diagnostics = Vec::<String>::new();
        let index_by_key: HashMap<(String, i64), usize> = candidates
            .iter()
            .enumerate()
            .map(|(idx, c)| ((c.entry.book_name.clone(), c.entry.uid), idx))
            .collect();

        // ---------------------------------------------------------------------
        // Path 1: ST Deterministic Green-Light (with deduplicated corpus IDF)
        // ---------------------------------------------------------------------
        let green_out = evaluate_green_light(
            &candidates,
            &request.scan,
            &request.green_light_config,
            macros,
        );
        diagnostics.extend(green_out.diagnostics);

        let mut constant_indices = Vec::<usize>::new();
        let mut tier_a_dynamic = Vec::<(usize, WorldInfoRecallSource, f32)>::new();
        let mut tier_b_green = Vec::<(usize, f32)>::new();
        let mut sources_by_idx = HashMap::<usize, Vec<WorldInfoRecallSource>>::new();
        let mut raw_score_by_idx = HashMap::<usize, f32>::new();
        let mut seed_indices = Vec::<usize>::new();

        for hit in &green_out.hits {
            let idx = hit.candidate_index;
            let src = match hit.reason {
                GreenLightHitReason::Constant => {
                    constant_indices.push(idx);
                    WorldInfoRecallSource::Constant
                }
                GreenLightHitReason::Sticky => {
                    tier_a_dynamic.push((idx, WorldInfoRecallSource::Sticky, 100.0));
                    seed_indices.push(idx);
                    WorldInfoRecallSource::Sticky
                }
                GreenLightHitReason::DecoratorActivate => {
                    tier_a_dynamic.push((idx, WorldInfoRecallSource::Decorator, 100.0));
                    seed_indices.push(idx);
                    WorldInfoRecallSource::Decorator
                }
                GreenLightHitReason::ForcedActivate => {
                    tier_a_dynamic.push((idx, WorldInfoRecallSource::GreenLight, 100.0));
                    seed_indices.push(idx);
                    WorldInfoRecallSource::GreenLight
                }
                GreenLightHitReason::KeywordDirect | GreenLightHitReason::KeywordRecursive => {
                    let s = if hit.specificity_score > 0.0 {
                        hit.specificity_score
                    } else {
                        hit.match_score as f32
                    };
                    tier_b_green.push((idx, s));
                    seed_indices.push(idx);
                    WorldInfoRecallSource::GreenLight
                }
            };
            push_unique_source(&mut sources_by_idx, idx, src);
            let recorded_raw = if hit.specificity_score > 0.0 {
                hit.specificity_score
            } else {
                hit.match_score as f32
            };
            raw_score_by_idx.entry(idx).or_insert(recorded_raw);
        }

        let query_text = build_recent_query_text(&request.scan.messages, 2);

        // ---------------------------------------------------------------------
        // Path 2: SQLite FTS5 Trigram (+ short-query INSTR fallback)
        // ---------------------------------------------------------------------
        let mut rrf_scores = HashMap::<usize, f32>::new();
        if !request.enable_fts {
            diagnostics.push("fts: disabled".to_string());
        } else if query_text.is_empty() {
            diagnostics.push("fts: skipped (empty query text)".to_string());
        } else {
            let fts_hits = self
                .world_info_repository
                .search_entries_fts(&query_text, Some(&unique_book_names), false, 30)
                .await
                .map_err(|err| {
                    ApplicationError::InternalError(format!(
                        "WorldInfo FTS5 recall failed for books {:?}: {err}",
                        unique_book_names
                    ))
                })?;
            for (rank, hit) in fts_hits.into_iter().enumerate() {
                if let Some(&idx) = index_by_key.get(&(hit.entry.book_name.clone(), hit.entry.uid))
                {
                    *rrf_scores.entry(idx).or_insert(0.0) += 1.0 / (RRF_K + (rank + 1) as f32);
                    push_unique_source(&mut sources_by_idx, idx, WorldInfoRecallSource::Fts5);
                    raw_score_by_idx
                        .entry(idx)
                        .and_modify(|s| *s = s.max(hit.rank))
                        .or_insert(hit.rank);
                    if seed_indices.len() < 12 && !seed_indices.contains(&idx) {
                        seed_indices.push(idx);
                    }
                }
            }
        }

        // ---------------------------------------------------------------------
        // Path 3: Isolated Vector Semantic Search (`vectors-v2.redb`)
        // ---------------------------------------------------------------------
        if !request.enable_vector {
            diagnostics.push("vector: disabled".to_string());
        } else if query_text.is_empty() {
            diagnostics.push("vector: skipped (empty query text)".to_string());
        } else if request.vector_top_k == 0 {
            diagnostics.push("vector: skipped (vector_top_k=0)".to_string());
        } else {
            let vector_hits = self
                .query_vector_books(
                    &unique_book_names,
                    request.local_embedding_model,
                    &query_text,
                    request.vector_top_k,
                    request.vector_threshold,
                    &mut diagnostics,
                )
                .await?;
            let mut all_matches = Vec::<(usize, f32)>::new();
            for (book, uid, score) in vector_hits {
                if let Some(&idx) = index_by_key.get(&(book, uid)) {
                    all_matches.push((idx, score));
                }
            }
            for (rank, (idx, score)) in all_matches.into_iter().enumerate() {
                *rrf_scores.entry(idx).or_insert(0.0) += 1.2 / (RRF_K + (rank + 1) as f32);
                push_unique_source(&mut sources_by_idx, idx, WorldInfoRecallSource::Vector);
                raw_score_by_idx
                    .entry(idx)
                    .and_modify(|s| *s = s.max(score))
                    .or_insert(score);
                if seed_indices.len() < 12 && !seed_indices.contains(&idx) {
                    seed_indices.push(idx);
                }
            }
        }

        // ---------------------------------------------------------------------
        // Path 4: SQLite `world_edges` Multi-Hop Entity-Relation Expansion
        // ---------------------------------------------------------------------
        if !request.enable_graph {
            diagnostics.push("graph: disabled".to_string());
        } else if request.graph_max_depth == 0 {
            diagnostics.push("graph: skipped (graph_max_depth=0)".to_string());
        } else {
            let graph_seeds: Vec<(String, i64)> = seed_indices
                .iter()
                .take(8)
                .map(|&seed_idx| {
                    let seed_entry = &candidates[seed_idx].entry;
                    (seed_entry.book_name.clone(), seed_entry.uid)
                })
                .collect();
            let neighbor_weights = self
                .expand_graph_neighbors(
                    &graph_seeds,
                    &unique_book_names,
                    request.graph_max_depth.clamp(1, 2),
                    request.graph_min_edge_weight,
                    &mut diagnostics,
                )
                .await?;
            let mut graph_scores = HashMap::<usize, f32>::new();
            for ((book, uid), weight) in neighbor_weights {
                if let Some(&nbr_idx) = index_by_key.get(&(book, uid))
                    && !candidates[nbr_idx].entry.disabled
                {
                    *graph_scores.entry(nbr_idx).or_insert(0.0) += weight;
                }
            }
            let mut graph_ranked: Vec<(usize, f32)> = graph_scores.into_iter().collect();
            graph_ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            for (rank, (idx, score)) in graph_ranked.into_iter().take(20).enumerate() {
                *rrf_scores.entry(idx).or_insert(0.0) += 0.9 / (RRF_K + (rank + 1) as f32);
                push_unique_source(&mut sources_by_idx, idx, WorldInfoRecallSource::Graph);
                raw_score_by_idx
                    .entry(idx)
                    .and_modify(|s| *s = s.max(score))
                    .or_insert(score);
            }
        }

        // ---------------------------------------------------------------------
        // Partition Candidates by Stage, Outlet Role, & Insertion Strategy
        // ---------------------------------------------------------------------
        let strategy = request.green_light_config.insertion_strategy;
        let (effective_budget, safety_ceiling) = compute_effective_budget_and_ceiling(request);

        let mut consumed = HashSet::<usize>::new();
        let mut outlet_constants = Vec::<usize>::new();
        let mut regular_constants = Vec::<usize>::new();
        for idx in constant_indices {
            if !consumed.insert(idx) {
                continue;
            }
            if is_named_outlet(&candidates[idx].entry) {
                outlet_constants.push(idx);
            } else {
                regular_constants.push(idx);
            }
        }

        let sort_const_evenly = |list: &mut Vec<usize>| {
            list.sort_by(|&a, &b| {
                scope_priority(candidates[a].scope, strategy)
                    .cmp(&scope_priority(candidates[b].scope, strategy))
                    .then_with(|| {
                        candidates[b]
                            .entry
                            .display_order
                            .cmp(&candidates[a].entry.display_order)
                    })
                    .then_with(|| candidates[a].book_rank.cmp(&candidates[b].book_rank))
                    .then_with(|| candidates[a].entry.uid.cmp(&candidates[b].entry.uid))
            });
        };
        sort_const_scoped_indices(&mut outlet_constants, &candidates, strategy);

        let (mut local_constants, mut global_constants, mut evenly_constants) =
            (Vec::new(), Vec::new(), Vec::new());
        if strategy == WorldInfoInsertionStrategy::Evenly {
            evenly_constants = regular_constants;
            sort_const_evenly(&mut evenly_constants);
        } else {
            for idx in regular_constants {
                if is_local_scope(candidates[idx].scope) {
                    local_constants.push(idx);
                } else {
                    global_constants.push(idx);
                }
            }
            sort_const_scoped_indices(&mut local_constants, &candidates, strategy);
            sort_const_scoped_indices(&mut global_constants, &candidates, strategy);
        }

        let mut all_dynamic = Vec::<DynamicCandidate>::new();
        for (idx, _, score) in tier_a_dynamic {
            if consumed.insert(idx) {
                all_dynamic.push(DynamicCandidate {
                    idx,
                    tier: "tier_a",
                    tier_rank: 0,
                    fused_score: score,
                });
            }
        }
        for (idx, score) in tier_b_green {
            if consumed.insert(idx) {
                all_dynamic.push(DynamicCandidate {
                    idx,
                    tier: "tier_b",
                    tier_rank: 1,
                    fused_score: 50.0 + score + rrf_scores.get(&idx).copied().unwrap_or(0.0),
                });
            }
        }
        let mut tier_c_items: Vec<(usize, f32)> = rrf_scores
            .into_iter()
            .filter(|(idx, _)| !consumed.contains(idx) && !candidates[*idx].entry.disabled)
            .collect();
        tier_c_items.sort_by(|a, b| b.1.total_cmp(&a.1));
        for (idx, score) in tier_c_items {
            if consumed.insert(idx) {
                all_dynamic.push(DynamicCandidate {
                    idx,
                    tier: "tier_c",
                    tier_rank: 2,
                    fused_score: score,
                });
            }
        }

        let (mut outlet_dynamic, regular_dynamic): (Vec<_>, Vec<_>) = all_dynamic
            .into_iter()
            .partition(|item| is_named_outlet(&candidates[item.idx].entry));

        let sort_dyn_evenly = |list: &mut Vec<DynamicCandidate>| {
            list.sort_by(|a, b| {
                a.tier_rank
                    .cmp(&b.tier_rank)
                    .then_with(|| {
                        scope_priority(candidates[a.idx].scope, strategy)
                            .cmp(&scope_priority(candidates[b.idx].scope, strategy))
                    })
                    .then_with(|| b.fused_score.total_cmp(&a.fused_score))
                    .then_with(|| {
                        candidates[b.idx]
                            .entry
                            .display_order
                            .cmp(&candidates[a.idx].entry.display_order)
                    })
                    .then_with(|| {
                        candidates[a.idx]
                            .book_rank
                            .cmp(&candidates[b.idx].book_rank)
                    })
                    .then_with(|| {
                        candidates[a.idx]
                            .entry
                            .uid
                            .cmp(&candidates[b.idx].entry.uid)
                    })
            });
        };
        sort_dyn_scoped_items(&mut outlet_dynamic, &candidates);

        let has_local_dynamic = regular_dynamic
            .iter()
            .any(|item| is_local_scope(candidates[item.idx].scope));
        let has_global_dynamic = regular_dynamic
            .iter()
            .any(|item| !is_local_scope(candidates[item.idx].scope));

        let (mut local_dynamic, mut global_dynamic, mut evenly_dynamic) =
            (Vec::new(), Vec::new(), Vec::new());
        if strategy == WorldInfoInsertionStrategy::Evenly {
            evenly_dynamic = regular_dynamic;
            sort_dyn_evenly(&mut evenly_dynamic);
        } else {
            let (local_d, global_d): (Vec<_>, Vec<_>) = regular_dynamic
                .into_iter()
                .partition(|item| is_local_scope(candidates[item.idx].scope));
            local_dynamic = local_d;
            global_dynamic = global_d;
            sort_dyn_scoped_items(&mut local_dynamic, &candidates);
            sort_dyn_scoped_items(&mut global_dynamic, &candidates);
        }

        let has_local_books = candidates
            .iter()
            .any(|c| !c.entry.disabled && is_local_scope(c.scope));
        let global_dynamic_pool_cap =
            if has_local_books && strategy != WorldInfoInsertionStrategy::GlobalFirst {
                Some((effective_budget * GLOBAL_DYNAMIC_SHARE_PCT) / 100)
            } else {
                None
            };

        Ok(WorldInfoActivationSession {
            compilation_mode: request.compilation_mode,
            strategy,
            tokenizer_model: request.tokenizer_model.clone(),
            prev_timed_state: request.scan.timed_state.clone(),
            candidates,
            compiler_metadata_candidates: Vec::new(),
            sources_by_idx,
            raw_score_by_idx,
            outlet_constants,
            outlet_dynamic,
            local_constants,
            global_constants,
            evenly_constants,
            local_dynamic,
            global_dynamic,
            evenly_dynamic,
            has_local_dynamic,
            has_global_dynamic,
            global_dynamic_pool_cap,
            l0_catalog_text,
            l0_catalog_tokens,
            diagnostics,
            ledger: BudgetLedger {
                effective_budget,
                safety_ceiling,
                agent_l2_quota: (effective_budget * 40) / 100,
                ..BudgetLedger::default()
            },
            static_admitted: false,
            dynamic_admitted: false,
            compiler_runtime_plan: None,
        })
    }

    /// Compiler-mode lightweight activation that avoids full-book `list_entries` scans and
    /// full-corpus `evaluate_green_light`.
    ///
    /// Keeps lightweight header stubs (`WorldEntryHeader::to_matcher_stub()`) for all scoped
    /// entries so `record_compiler_plan_result` and `finalize()` preserve exact trace scope
    /// attribution and `TimedWorldInfoState` transitions, while batch-hydrating and evaluating
    /// ONLY enabled named `position == 7` outlets via `get_entries_by_keys` when present.
    pub(crate) async fn begin_compiler_activation(
        &self,
        request: &WorldInfoActivationRequest,
        preloaded_headers: &[WorldEntryHeader],
        macros: &MacroEngine,
    ) -> Result<WorldInfoActivationSession, ApplicationError> {
        if request.scoped_books.is_empty() {
            return Ok(WorldInfoActivationSession::empty(
                request.scan.timed_state.clone(),
            ));
        }

        let mut book_meta = HashMap::<&str, (WorldBookScope, usize)>::new();
        for (rank, (scope, book_name)) in request.scoped_books.iter().enumerate() {
            if book_name.trim().is_empty() {
                continue;
            }
            book_meta
                .entry(book_name.as_str())
                .or_insert((*scope, rank));
        }
        if book_meta.is_empty() {
            return Ok(WorldInfoActivationSession::empty(
                request.scan.timed_state.clone(),
            ));
        }

        let mut seen_entry_keys = HashSet::<(&str, i64)>::new();
        let mut metadata_candidates = Vec::<GreenLightCandidate>::new();
        let mut outlet_keys = Vec::<(String, i64)>::new();
        let mut outlet_meta_by_key = HashMap::<(String, i64), (WorldBookScope, usize)>::new();

        for header in preloaded_headers {
            let Some(&(scope, book_rank)) = book_meta.get(header.book_name.as_str()) else {
                continue;
            };
            if !seen_entry_keys.insert((header.book_name.as_str(), header.uid)) {
                continue;
            }
            metadata_candidates.push(GreenLightCandidate {
                scope,
                book_rank,
                entry: header.to_matcher_stub(),
            });
            if !header.disabled && header.position == 7 && !header.outlet_name.trim().is_empty() {
                let key = (header.book_name.clone(), header.uid);
                outlet_meta_by_key.insert(key.clone(), (scope, book_rank));
                outlet_keys.push(key);
            }
        }

        if metadata_candidates.is_empty() {
            return Ok(WorldInfoActivationSession::empty(
                request.scan.timed_state.clone(),
            ));
        }

        let (l0_catalog_text, l0_catalog_tokens) =
            if request.compilation_mode == CompilationMode::Agent {
                let enabled_stubs: Vec<&WorldEntry> = metadata_candidates
                    .iter()
                    .map(|c| &c.entry)
                    .filter(|e| !e.disabled)
                    .collect();
                build_l0_catalog(&enabled_stubs)
            } else {
                (String::new(), 0)
            };

        let strategy = request.green_light_config.insertion_strategy;
        let (effective_budget, safety_ceiling) = compute_effective_budget_and_ceiling(request);

        let mut outlet_candidates = Vec::<GreenLightCandidate>::new();
        let mut sources_by_idx = HashMap::<usize, Vec<WorldInfoRecallSource>>::new();
        let mut raw_score_by_idx = HashMap::<usize, f32>::new();
        let mut outlet_constants = Vec::<usize>::new();
        let mut outlet_dynamic = Vec::<DynamicCandidate>::new();
        let mut diagnostics = Vec::<String>::new();

        if !outlet_keys.is_empty() {
            let fetched = self
                .world_info_repository
                .get_entries_by_keys(&outlet_keys)
                .await?;
            let mut fetched_by_key: HashMap<(String, i64), WorldEntry> = fetched
                .into_iter()
                .map(|entry| ((entry.book_name.clone(), entry.uid), entry))
                .collect();

            for key in &outlet_keys {
                if let Some(entry) = fetched_by_key.remove(key)
                    && !entry.disabled
                    && is_named_outlet(&entry)
                    && let Some(&(scope, book_rank)) = outlet_meta_by_key.get(key)
                {
                    outlet_candidates.push(GreenLightCandidate {
                        scope,
                        book_rank,
                        entry,
                    });
                }
            }

            if !outlet_candidates.is_empty() {
                let green_out = evaluate_green_light(
                    &outlet_candidates,
                    &request.scan,
                    &request.green_light_config,
                    macros,
                );
                diagnostics.extend(green_out.diagnostics);

                let mut constant_indices = Vec::<usize>::new();
                let mut tier_a_dynamic = Vec::<(usize, f32)>::new();
                let mut tier_b_green = Vec::<(usize, f32)>::new();

                for hit in &green_out.hits {
                    let idx = hit.candidate_index;
                    let src = match hit.reason {
                        GreenLightHitReason::Constant => {
                            constant_indices.push(idx);
                            WorldInfoRecallSource::Constant
                        }
                        GreenLightHitReason::Sticky => {
                            tier_a_dynamic.push((idx, 100.0));
                            WorldInfoRecallSource::Sticky
                        }
                        GreenLightHitReason::DecoratorActivate => {
                            tier_a_dynamic.push((idx, 100.0));
                            WorldInfoRecallSource::Decorator
                        }
                        GreenLightHitReason::ForcedActivate => {
                            tier_a_dynamic.push((idx, 100.0));
                            WorldInfoRecallSource::GreenLight
                        }
                        GreenLightHitReason::KeywordDirect
                        | GreenLightHitReason::KeywordRecursive => {
                            let s = if hit.specificity_score > 0.0 {
                                hit.specificity_score
                            } else {
                                hit.match_score as f32
                            };
                            tier_b_green.push((idx, s));
                            WorldInfoRecallSource::GreenLight
                        }
                    };
                    push_unique_source(&mut sources_by_idx, idx, src);
                    let recorded_raw = if hit.specificity_score > 0.0 {
                        hit.specificity_score
                    } else {
                        hit.match_score as f32
                    };
                    raw_score_by_idx.entry(idx).or_insert(recorded_raw);
                }

                let mut consumed = HashSet::<usize>::new();
                for idx in constant_indices {
                    if consumed.insert(idx) && is_named_outlet(&outlet_candidates[idx].entry) {
                        outlet_constants.push(idx);
                    }
                }
                sort_const_scoped_indices(&mut outlet_constants, &outlet_candidates, strategy);

                for (idx, score) in tier_a_dynamic {
                    if consumed.insert(idx) && is_named_outlet(&outlet_candidates[idx].entry) {
                        outlet_dynamic.push(DynamicCandidate {
                            idx,
                            tier: "tier_a",
                            tier_rank: 0,
                            fused_score: score,
                        });
                    }
                }
                for (idx, score) in tier_b_green {
                    if consumed.insert(idx) && is_named_outlet(&outlet_candidates[idx].entry) {
                        outlet_dynamic.push(DynamicCandidate {
                            idx,
                            tier: "tier_b",
                            tier_rank: 1,
                            fused_score: 50.0 + score,
                        });
                    }
                }
                sort_dyn_scoped_items(&mut outlet_dynamic, &outlet_candidates);
            }
        }

        let has_local_books = metadata_candidates
            .iter()
            .any(|c| !c.entry.disabled && is_local_scope(c.scope));
        let global_dynamic_pool_cap =
            if has_local_books && strategy != WorldInfoInsertionStrategy::GlobalFirst {
                Some((effective_budget * GLOBAL_DYNAMIC_SHARE_PCT) / 100)
            } else {
                None
            };

        Ok(WorldInfoActivationSession {
            compilation_mode: request.compilation_mode,
            strategy,
            tokenizer_model: request.tokenizer_model.clone(),
            prev_timed_state: request.scan.timed_state.clone(),
            candidates: outlet_candidates,
            compiler_metadata_candidates: metadata_candidates,
            sources_by_idx,
            raw_score_by_idx,
            outlet_constants,
            outlet_dynamic,
            local_constants: Vec::new(),
            global_constants: Vec::new(),
            evenly_constants: Vec::new(),
            local_dynamic: Vec::new(),
            global_dynamic: Vec::new(),
            evenly_dynamic: Vec::new(),
            has_local_dynamic: false,
            has_global_dynamic: false,
            global_dynamic_pool_cap,
            l0_catalog_text,
            l0_catalog_tokens,
            diagnostics,
            ledger: BudgetLedger {
                effective_budget,
                safety_ceiling,
                agent_l2_quota: (effective_budget * 40) / 100,
                ..BudgetLedger::default()
            },
            static_admitted: false,
            dynamic_admitted: false,
            compiler_runtime_plan: None,
        })
    }

    /// Stage 0.5: Evaluates ONLY named `position == 7` outlets before Preset static prompts run
    /// and registers each outlet immediately into `TemplateSession` so subsequent outlets and
    /// Preset prompts can reference `{{outlet::name}}`.
    pub(crate) async fn admit_pre_preset_outlets(
        &self,
        session: &mut WorldInfoActivationSession,
        macros: &MacroEngine,
        renderer: Option<&WorldInfoRenderContext<'_>>,
    ) -> Result<(), ApplicationError> {
        let outlet_consts = std::mem::take(&mut session.outlet_constants);
        if !outlet_consts.is_empty() {
            self.admit_constant_indices(
                &outlet_consts,
                &session.candidates,
                &session.tokenizer_model,
                macros,
                renderer,
                None,
                &mut session.ledger,
            )
            .await?;
        }
        let outlet_dyn = std::mem::take(&mut session.outlet_dynamic);
        if !outlet_dyn.is_empty() {
            self.admit_dynamic_items(
                outlet_dyn,
                &session.candidates,
                &mut session.sources_by_idx,
                &session.raw_score_by_idx,
                session.compilation_mode,
                &session.tokenizer_model,
                macros,
                renderer,
                None,
                &mut session.ledger,
            )
            .await?;
        }
        Ok(())
    }

    /// Stage 1: Evaluates `constant = true` entries inside `StaticPrefix` AFTER Preset/Character/
    /// Persona prompts have evaluated. Pure-static constants remain in `StaticPrefix`; volatile
    /// constants automatically isolate into `ephemeral_dynamic_entries` for Stage 2 (`EphemeralTail`).
    pub(crate) async fn admit_static_stage(
        &self,
        session: &mut WorldInfoActivationSession,
        macros: &MacroEngine,
        renderer: Option<&WorldInfoRenderContext<'_>>,
    ) -> Result<(), ApplicationError> {
        if session.static_admitted {
            return Ok(());
        }
        session.static_admitted = true;

        match session.strategy {
            WorldInfoInsertionStrategy::GlobalFirst => {
                let global_consts = std::mem::take(&mut session.global_constants);
                let local_consts = std::mem::take(&mut session.local_constants);
                self.admit_constant_indices(
                    &global_consts,
                    &session.candidates,
                    &session.tokenizer_model,
                    macros,
                    renderer,
                    None,
                    &mut session.ledger,
                )
                .await?;
                self.admit_constant_indices(
                    &local_consts,
                    &session.candidates,
                    &session.tokenizer_model,
                    macros,
                    renderer,
                    None,
                    &mut session.ledger,
                )
                .await?;
            }
            WorldInfoInsertionStrategy::CharacterFirst => {
                let local_consts = std::mem::take(&mut session.local_constants);
                let global_consts = std::mem::take(&mut session.global_constants);
                self.admit_constant_indices(
                    &local_consts,
                    &session.candidates,
                    &session.tokenizer_model,
                    macros,
                    renderer,
                    None,
                    &mut session.ledger,
                )
                .await?;
                let global_const_total_ceiling = compute_global_constant_total_ceiling(
                    session.ledger.effective_budget,
                    session.ledger.non_exempt_used_tokens,
                    session.has_local_dynamic,
                    session.has_global_dynamic,
                    session.global_dynamic_pool_cap,
                    true,
                );
                session.ledger.global_constant_ceiling = global_const_total_ceiling;
                self.admit_constant_indices(
                    &global_consts,
                    &session.candidates,
                    &session.tokenizer_model,
                    macros,
                    renderer,
                    global_const_total_ceiling,
                    &mut session.ledger,
                )
                .await?;
            }
            WorldInfoInsertionStrategy::Evenly => {
                let evenly_consts = std::mem::take(&mut session.evenly_constants);
                // Interleave Character and Global constants by display_order while still reserving
                // a dynamic floor against ordinary Global constants when dynamic hits await Stage 2.
                let global_const_total_ceiling = compute_global_constant_total_ceiling(
                    session.ledger.effective_budget,
                    session.ledger.non_exempt_used_tokens,
                    session.has_local_dynamic,
                    session.has_global_dynamic,
                    session.global_dynamic_pool_cap,
                    false,
                );
                session.ledger.global_constant_ceiling = global_const_total_ceiling;
                self.admit_constant_indices(
                    &evenly_consts,
                    &session.candidates,
                    &session.tokenizer_model,
                    macros,
                    renderer,
                    global_const_total_ceiling,
                    &mut session.ledger,
                )
                .await?;
            }
        }
        sort_static_constant_entries(
            &mut session.ledger.static_constant_entries,
            session.strategy,
        );
        Ok(())
    }

    /// Stage 2: Evaluates `constant = false` dynamic entries inside `EphemeralTail` AFTER
    /// `StaticPrefix` has been frozen and History/`in_chat` prompts have evaluated.
    pub(crate) async fn admit_dynamic_stage(
        &self,
        session: &mut WorldInfoActivationSession,
        macros: &MacroEngine,
        renderer: Option<&WorldInfoRenderContext<'_>>,
    ) -> Result<(), ApplicationError> {
        if session.dynamic_admitted {
            return Ok(());
        }
        session.dynamic_admitted = true;

        match session.strategy {
            WorldInfoInsertionStrategy::GlobalFirst => {
                let global_dyn = std::mem::take(&mut session.global_dynamic);
                let local_dyn = std::mem::take(&mut session.local_dynamic);
                self.admit_dynamic_items(
                    global_dyn,
                    &session.candidates,
                    &mut session.sources_by_idx,
                    &session.raw_score_by_idx,
                    session.compilation_mode,
                    &session.tokenizer_model,
                    macros,
                    renderer,
                    None,
                    &mut session.ledger,
                )
                .await?;
                self.admit_dynamic_items(
                    local_dyn,
                    &session.candidates,
                    &mut session.sources_by_idx,
                    &session.raw_score_by_idx,
                    session.compilation_mode,
                    &session.tokenizer_model,
                    macros,
                    renderer,
                    None,
                    &mut session.ledger,
                )
                .await?;
            }
            WorldInfoInsertionStrategy::CharacterFirst => {
                let local_dyn = std::mem::take(&mut session.local_dynamic);
                let global_dyn = std::mem::take(&mut session.global_dynamic);
                self.admit_dynamic_items(
                    local_dyn,
                    &session.candidates,
                    &mut session.sources_by_idx,
                    &session.raw_score_by_idx,
                    session.compilation_mode,
                    &session.tokenizer_model,
                    macros,
                    renderer,
                    None,
                    &mut session.ledger,
                )
                .await?;
                self.admit_dynamic_items(
                    global_dyn,
                    &session.candidates,
                    &mut session.sources_by_idx,
                    &session.raw_score_by_idx,
                    session.compilation_mode,
                    &session.tokenizer_model,
                    macros,
                    renderer,
                    session.global_dynamic_pool_cap,
                    &mut session.ledger,
                )
                .await?;
            }
            WorldInfoInsertionStrategy::Evenly => {
                let evenly_dyn = std::mem::take(&mut session.evenly_dynamic);
                self.admit_dynamic_items(
                    evenly_dyn,
                    &session.candidates,
                    &mut session.sources_by_idx,
                    &session.raw_score_by_idx,
                    session.compilation_mode,
                    &session.tokenizer_model,
                    macros,
                    renderer,
                    session.global_dynamic_pool_cap,
                    &mut session.ledger,
                )
                .await?;
            }
        }
        sort_ephemeral_dynamic_entries(
            &mut session.ledger.ephemeral_dynamic_entries,
            session.strategy,
        );
        Ok(())
    }

    async fn render_candidate_text(
        &self,
        raw_text: &str,
        entry: &WorldEntry,
        macros: &MacroEngine,
        renderer: Option<&WorldInfoRenderContext<'_>>,
    ) -> Result<RenderedCandidate, ApplicationError> {
        if let Some(ctx) = renderer {
            let checkpoint = ctx.template_session.checkpoint();
            let source_label = format!("worldinfo:{}", entry.canonical_ref());
            let tracked = ctx
                .template_session
                .evaluate_segment_in_book_tracked(
                    raw_text,
                    &source_label,
                    Some(&entry.book_name),
                    None,
                )
                .await?;
            let wi_macros = ctx.template_session.macro_engine_snapshot();
            let rendered = match RegexService::apply_preloaded_scripts_with_fallback(
                ctx.regex_scripts,
                &tracked.rendered,
                RegexExecutionOptions {
                    placement: Some(RegexPlacement::WorldInfo),
                    is_markdown: false,
                    is_prompt: true,
                    is_edit: false,
                    depth: None,
                },
                Some(&wi_macros),
                ctx.js_regex_fallback,
            ) {
                Ok(text) => text,
                Err(err) => {
                    ctx.template_session.rollback(checkpoint);
                    return Err(err);
                }
            };
            Ok(RenderedCandidate {
                rendered,
                accessed_volatile_state: tracked.accessed_volatile_state,
                checkpoint: Some(checkpoint),
                pre_rendered: true,
            })
        } else {
            let (rendered, accessed_volatile_state) = render_entry_text_tracked(raw_text, macros);
            Ok(RenderedCandidate {
                rendered,
                accessed_volatile_state,
                checkpoint: None,
                pre_rendered: false,
            })
        }
    }

    fn rollback_candidate(
        renderer: Option<&WorldInfoRenderContext<'_>>,
        checkpoint: Option<TemplateSessionCheckpoint>,
    ) -> bool {
        if let (Some(ctx), Some(cp)) = (renderer, checkpoint) {
            ctx.template_session.rollback(cp)
        } else {
            false
        }
    }

    fn register_outlet_immediately(
        outlets: &mut HashMap<String, String>,
        renderer: Option<&WorldInfoRenderContext<'_>>,
        entry: &WorldEntry,
        rendered_text: &str,
    ) {
        record_outlet(outlets, entry, rendered_text);
        if is_named_outlet(entry)
            && let Some(ctx) = renderer
        {
            ctx.template_session
                .set_outlet(entry.outlet_name.clone(), rendered_text.to_owned());
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn admit_constant_indices(
        &self,
        indices: &[usize],
        candidates: &[GreenLightCandidate],
        tokenizer_model: &str,
        macros: &MacroEngine,
        renderer: Option<&WorldInfoRenderContext<'_>>,
        global_total_ceiling: Option<usize>,
        ledger: &mut BudgetLedger,
    ) -> Result<(), ApplicationError> {
        for &idx in indices {
            let cand = &candidates[idx];
            let entry = &cand.entry;
            let is_global_entry = !is_local_scope(cand.scope);
            let rendered = self
                .render_candidate_text(&entry.content, entry, macros, renderer)
                .await?;
            if rendered.rendered.trim().is_empty() {
                ledger.push_trace_entry(build_trace_entry(TraceEntryInput {
                    entry,
                    scope: cand.scope,
                    tier: "tier_a_constant",
                    sources: vec![WorldInfoRecallSource::Constant],
                    raw_score: 1.0,
                    fused_score: 100.0,
                    injected_level: WorldInfoInjectedLevel::Dropped,
                    tokens: 0,
                    dropped_reason: Some("empty_after_render"),
                    volatile_isolated: false,
                    ejs_rolled_back: false,
                }));
                continue;
            }

            let tokens = self
                .count_tokens_cached(tokenizer_model, &rendered.rendered, entry)
                .await;
            let (within_total, mut drop_reason) =
                ledger.check_entry_budget(entry.ignore_budget, tokens);
            // Enforce the reserved dynamic floor against non-exempt budget usage (not an isolated
            // global counter) so already-consumed Local tokens are accurately accounted for while
            // `ignore_budget` entries do not starve ordinary entries (P1-1 / R2-P1-03).
            let within_reserved = if entry.ignore_budget || !is_global_entry {
                true
            } else {
                global_total_ceiling.is_none_or(|cap| ledger.non_exempt_used_tokens + tokens <= cap)
            };
            if within_total && !within_reserved {
                drop_reason = "global_constant_pool_exceeded";
            }

            if within_total && within_reserved {
                let is_outlet = is_named_outlet(entry);
                let is_volatile = rendered.accessed_volatile_state;
                let volatile_isolated = !is_outlet && is_volatile;
                let pool = if is_outlet {
                    BudgetPool::Outlet
                } else if is_volatile {
                    BudgetPool::VolatileConstant
                } else if is_local_scope(cand.scope) {
                    BudgetPool::LocalConstant
                } else {
                    BudgetPool::GlobalConstant
                };
                ledger.record_admitted_tokens(pool, tokens, entry.ignore_budget);
                Self::register_outlet_immediately(
                    &mut ledger.outlets,
                    renderer,
                    entry,
                    &rendered.rendered,
                );
                ledger.activated_refs.insert(entry.canonical_ref());
                let tier = if volatile_isolated {
                    "tier_a_constant_dynamic"
                } else {
                    "tier_a_constant"
                };
                let injected = InjectedWorldEntry {
                    entry: entry.clone(),
                    scope: cand.scope,
                    book_rank: cand.book_rank,
                    level: WorldInfoInjectedLevel::L2,
                    rendered_text: rendered.rendered,
                    tokens,
                    tier,
                    sources: vec![WorldInfoRecallSource::Constant],
                    pre_rendered: rendered.pre_rendered,
                    accessed_volatile_state: is_volatile,
                };
                if volatile_isolated {
                    ledger.ephemeral_dynamic_entries.push(injected);
                } else {
                    ledger.static_constant_entries.push(injected);
                }
                ledger.push_trace_entry(build_trace_entry(TraceEntryInput {
                    entry,
                    scope: cand.scope,
                    tier,
                    sources: vec![WorldInfoRecallSource::Constant],
                    raw_score: 1.0,
                    fused_score: 100.0,
                    injected_level: WorldInfoInjectedLevel::L2,
                    tokens,
                    dropped_reason: None,
                    volatile_isolated,
                    ejs_rolled_back: false,
                }));
            } else {
                let ejs_rolled_back = Self::rollback_candidate(renderer, rendered.checkpoint);
                ledger.push_trace_entry(build_trace_entry(TraceEntryInput {
                    entry,
                    scope: cand.scope,
                    tier: "tier_a_constant",
                    sources: vec![WorldInfoRecallSource::Constant],
                    raw_score: 1.0,
                    fused_score: 100.0,
                    injected_level: WorldInfoInjectedLevel::Dropped,
                    tokens,
                    dropped_reason: Some(drop_reason),
                    volatile_isolated: false,
                    ejs_rolled_back,
                }));
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn admit_dynamic_items(
        &self,
        items: Vec<DynamicCandidate>,
        candidates: &[GreenLightCandidate],
        sources_by_idx: &mut HashMap<usize, Vec<WorldInfoRecallSource>>,
        raw_score_by_idx: &HashMap<usize, f32>,
        compilation_mode: CompilationMode,
        tokenizer_model: &str,
        macros: &MacroEngine,
        renderer: Option<&WorldInfoRenderContext<'_>>,
        global_pool_cap: Option<usize>,
        ledger: &mut BudgetLedger,
    ) -> Result<(), ApplicationError> {
        for item in items {
            let cand = &candidates[item.idx];
            let entry = &cand.entry;
            let pool = if is_named_outlet(entry) {
                BudgetPool::Outlet
            } else if is_local_scope(cand.scope) {
                BudgetPool::LocalDynamic
            } else {
                BudgetPool::GlobalDynamic
            };
            let sources = sources_by_idx.remove(&item.idx).unwrap_or_default();
            let raw_score = raw_score_by_idx.get(&item.idx).copied().unwrap_or(0.0);

            let l2_rendered = self
                .render_candidate_text(&entry.content, entry, macros, renderer)
                .await?;
            if l2_rendered.rendered.trim().is_empty() {
                ledger.push_trace_entry(build_trace_entry(TraceEntryInput {
                    entry,
                    scope: cand.scope,
                    tier: item.tier,
                    sources,
                    raw_score,
                    fused_score: item.fused_score,
                    injected_level: WorldInfoInjectedLevel::Dropped,
                    tokens: 0,
                    dropped_reason: Some("empty_after_render"),
                    volatile_isolated: false,
                    ejs_rolled_back: false,
                }));
                continue;
            }

            let l2_tokens = self
                .count_tokens_cached(tokenizer_model, &l2_rendered.rendered, entry)
                .await;
            let (fits_total, mut drop_reason) =
                ledger.check_entry_budget(entry.ignore_budget, l2_tokens);

            let prefer_l2 = if l2_tokens <= SHORT_ENTRY_TOKEN_THRESHOLD {
                true
            } else {
                match compilation_mode {
                    CompilationMode::Standard => true,
                    CompilationMode::Agent => {
                        item.tier_rank <= 1
                            && ledger.agent_long_l2_count < AGENT_LONG_L2_MAX_ENTRIES
                            && ledger.agent_long_l2_used + l2_tokens <= ledger.agent_l2_quota
                    }
                }
            };

            let fits_pool = if entry.ignore_budget || !matches!(pool, BudgetPool::GlobalDynamic) {
                true
            } else {
                global_pool_cap.is_none_or(|cap| ledger.global_dynamic_used + l2_tokens <= cap)
            };
            if fits_total && !fits_pool {
                drop_reason = "global_dynamic_pool_exceeded";
            }

            if prefer_l2 && fits_total && fits_pool {
                ledger.record_admitted_tokens(pool, l2_tokens, entry.ignore_budget);
                if matches!(pool, BudgetPool::GlobalDynamic) && !entry.ignore_budget {
                    ledger.global_dynamic_used += l2_tokens;
                }
                if l2_tokens > SHORT_ENTRY_TOKEN_THRESHOLD {
                    ledger.agent_long_l2_used += l2_tokens;
                    ledger.agent_long_l2_count += 1;
                }
                Self::register_outlet_immediately(
                    &mut ledger.outlets,
                    renderer,
                    entry,
                    &l2_rendered.rendered,
                );
                ledger.activated_refs.insert(entry.canonical_ref());
                ledger.ephemeral_dynamic_entries.push(InjectedWorldEntry {
                    entry: entry.clone(),
                    scope: cand.scope,
                    book_rank: cand.book_rank,
                    level: WorldInfoInjectedLevel::L2,
                    rendered_text: l2_rendered.rendered,
                    tokens: l2_tokens,
                    tier: item.tier,
                    sources: sources.clone(),
                    pre_rendered: l2_rendered.pre_rendered,
                    accessed_volatile_state: l2_rendered.accessed_volatile_state,
                });
                ledger.push_trace_entry(build_trace_entry(TraceEntryInput {
                    entry,
                    scope: cand.scope,
                    tier: item.tier,
                    sources,
                    raw_score,
                    fused_score: item.fused_score,
                    injected_level: WorldInfoInjectedLevel::L2,
                    tokens: l2_tokens,
                    dropped_reason: None,
                    volatile_isolated: false,
                    ejs_rolled_back: false,
                }));
                continue;
            }

            let l2_rolled_back = Self::rollback_candidate(renderer, l2_rendered.checkpoint);

            if compilation_mode == CompilationMode::Standard {
                ledger.push_trace_entry(build_trace_entry(TraceEntryInput {
                    entry,
                    scope: cand.scope,
                    tier: item.tier,
                    sources,
                    raw_score,
                    fused_score: item.fused_score,
                    injected_level: WorldInfoInjectedLevel::Dropped,
                    tokens: l2_tokens,
                    dropped_reason: Some(drop_reason),
                    volatile_isolated: false,
                    ejs_rolled_back: l2_rolled_back,
                }));
                continue;
            }

            // Agent mode: L1 summary card with canonical ref hint for `worldinfo_read_entry`.
            let l1_reuses_content =
                entry.l1_card.trim().is_empty() || entry.l1_card == entry.content;
            let l1_base = if entry.l1_card.trim().is_empty() {
                &entry.content
            } else {
                &entry.l1_card
            };
            let l1_eval = self
                .render_candidate_text(l1_base, entry, macros, renderer)
                .await?;
            if l1_eval.rendered.trim().is_empty() {
                ledger.push_trace_entry(build_trace_entry(TraceEntryInput {
                    entry,
                    scope: cand.scope,
                    tier: item.tier,
                    sources,
                    raw_score,
                    fused_score: item.fused_score,
                    injected_level: WorldInfoInjectedLevel::Dropped,
                    tokens: 0,
                    dropped_reason: Some("empty_after_render"),
                    volatile_isolated: false,
                    ejs_rolled_back: l2_rolled_back,
                }));
                continue;
            }
            let l1_rendered = format!(
                "{}\n[ref: {}, {} lines]",
                l1_eval.rendered,
                entry.canonical_ref(),
                entry.line_count()
            );
            let l1_tokens = self.count_tokens_exact(tokenizer_model, &l1_rendered).await;
            let (l1_fits_total, mut l1_drop_reason) =
                ledger.check_entry_budget(entry.ignore_budget, l1_tokens);
            let l1_fits_pool = if entry.ignore_budget || !matches!(pool, BudgetPool::GlobalDynamic)
            {
                true
            } else {
                global_pool_cap.is_none_or(|cap| ledger.global_dynamic_used + l1_tokens <= cap)
            };
            if l1_fits_total && !l1_fits_pool {
                l1_drop_reason = "global_dynamic_pool_exceeded";
            }

            if l1_fits_total && l1_fits_pool {
                ledger.record_admitted_tokens(pool, l1_tokens, entry.ignore_budget);
                if matches!(pool, BudgetPool::GlobalDynamic) && !entry.ignore_budget {
                    ledger.global_dynamic_used += l1_tokens;
                }
                Self::register_outlet_immediately(
                    &mut ledger.outlets,
                    renderer,
                    entry,
                    &l1_rendered,
                );
                ledger.activated_refs.insert(entry.canonical_ref());
                ledger.ephemeral_dynamic_entries.push(InjectedWorldEntry {
                    entry: entry.clone(),
                    scope: cand.scope,
                    book_rank: cand.book_rank,
                    level: WorldInfoInjectedLevel::L1,
                    rendered_text: l1_rendered,
                    tokens: l1_tokens,
                    tier: item.tier,
                    sources: sources.clone(),
                    pre_rendered: l1_eval.pre_rendered,
                    accessed_volatile_state: l1_eval.accessed_volatile_state,
                });
                ledger.push_trace_entry(build_trace_entry(TraceEntryInput {
                    entry,
                    scope: cand.scope,
                    tier: item.tier,
                    sources,
                    raw_score,
                    fused_score: item.fused_score,
                    injected_level: WorldInfoInjectedLevel::L1,
                    tokens: l1_tokens,
                    dropped_reason: None,
                    volatile_isolated: false,
                    ejs_rolled_back: l2_rolled_back && !l1_reuses_content,
                }));
            } else {
                let l1_rolled_back = Self::rollback_candidate(renderer, l1_eval.checkpoint);
                ledger.push_trace_entry(build_trace_entry(TraceEntryInput {
                    entry,
                    scope: cand.scope,
                    tier: item.tier,
                    sources,
                    raw_score,
                    fused_score: item.fused_score,
                    injected_level: WorldInfoInjectedLevel::Dropped,
                    tokens: l1_tokens.min(l2_tokens),
                    dropped_reason: Some(l1_drop_reason),
                    volatile_isolated: false,
                    ejs_rolled_back: l2_rolled_back || l1_rolled_back,
                }));
            }
        }
        Ok(())
    }
}

/// Computes the TOTAL `used_tokens` ceiling for ordinary Global constant entries so they cannot
/// exhaust the budget reserved for pending Local dynamic or Global dynamic entries in Stage 2.
fn compute_global_constant_total_ceiling(
    effective_budget: usize,
    used_so_far: usize,
    has_local_dynamic: bool,
    has_global_dynamic: bool,
    global_dynamic_pool_cap: Option<usize>,
    protect_local_floor: bool,
) -> Option<usize> {
    if !has_local_dynamic && !has_global_dynamic {
        return None;
    }
    let remaining = effective_budget.saturating_sub(used_so_far);
    let mut reserve = 0usize;
    if has_local_dynamic && protect_local_floor {
        let local_target = (effective_budget * LOCAL_PRIORITY_FLOOR_PCT) / 100;
        reserve = reserve.max(local_target.saturating_sub(used_so_far));
    }
    if has_global_dynamic || has_local_dynamic {
        let dynamic_floor = (remaining * DYNAMIC_FLOOR_SHARE_PCT) / 100;
        let bounded_floor = if !has_local_dynamic {
            global_dynamic_pool_cap
                .map(|cap| dynamic_floor.min(cap))
                .unwrap_or(dynamic_floor)
        } else {
            dynamic_floor
        };
        reserve = reserve.max(bounded_floor);
    }
    Some(effective_budget.saturating_sub(reserve.min(remaining)))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;

    use crate::services::embedding_service::EmbeddingService;
    use crate::services::noop_deps_test_support::NoopDeps;
    use crate::services::tokenization_service::TokenizationService;
    use tt_contracts::byte_commit::CommitBegin;
    use tt_contracts::observability::WorldInfoTraceScope;
    use tt_contracts::world_info::WorldInfoListItem;
    use tt_domain::errors::DomainError;
    use tt_domain::ios_policy::{IosPolicyScope, resolve_ios_policy_activation_report};
    use tt_domain::models::world_info::matcher::{GreenLightConfig, GreenLightScanContext};
    use tt_domain::models::world_info::{WorldBookMeta, WorldEntryL1Source};
    use tt_ports::repositories::world_info_repository::{
        WorldBookReplaceMode, WorldEntryFtsHit, WorldInfoRepository,
    };

    use super::*;

    #[derive(Default)]
    struct CountingWorldInfoRepo {
        books: HashMap<String, Vec<WorldEntry>>,
        list_entries_calls: AtomicUsize,
        list_entries_for_books_calls: AtomicUsize,
        get_entries_by_keys_calls: AtomicUsize,
        last_requested_keys: Mutex<Vec<(String, i64)>>,
    }

    impl CountingWorldInfoRepo {
        fn with_books(books: HashMap<String, Vec<WorldEntry>>) -> Self {
            Self {
                books,
                ..Default::default()
            }
        }
    }

    #[async_trait]
    impl WorldInfoRepository for CountingWorldInfoRepo {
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
        async fn delete_world_info(&self, _: &str) -> Result<(), DomainError> {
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
            Ok(self.books.keys().cloned().collect())
        }
        async fn list_world_info(&self) -> Result<Vec<WorldInfoListItem>, DomainError> {
            Ok(Vec::new())
        }
        async fn get_world_book_meta(&self, _: &str) -> Result<Option<WorldBookMeta>, DomainError> {
            Ok(None)
        }
        async fn list_world_books_meta(&self) -> Result<Vec<WorldBookMeta>, DomainError> {
            Ok(Vec::new())
        }
        async fn list_entries(&self, book_name: &str) -> Result<Vec<WorldEntry>, DomainError> {
            self.list_entries_calls.fetch_add(1, Ordering::SeqCst);
            Ok(self.books.get(book_name).cloned().unwrap_or_default())
        }
        async fn list_entries_for_books(
            &self,
            book_names: &[String],
        ) -> Result<Vec<WorldEntry>, DomainError> {
            self.list_entries_for_books_calls
                .fetch_add(1, Ordering::SeqCst);
            let mut out = Vec::new();
            for book in book_names {
                if let Some(entries) = self.books.get(book) {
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
                .get(book_name)
                .and_then(|entries| entries.iter().find(|e| e.uid == uid).cloned()))
        }
        async fn get_entries_by_keys(
            &self,
            keys: &[(String, i64)],
        ) -> Result<Vec<WorldEntry>, DomainError> {
            self.get_entries_by_keys_calls
                .fetch_add(1, Ordering::SeqCst);
            *self.last_requested_keys.lock().unwrap() = keys.to_vec();
            let mut out = Vec::new();
            for (book, uid) in keys {
                if let Some(entry) = self
                    .books
                    .get(book)
                    .and_then(|entries| entries.iter().find(|e| e.uid == *uid))
                {
                    out.push(entry.clone());
                }
            }
            Ok(out)
        }
        async fn upsert_entry(&self, _: &str, _: WorldEntry) -> Result<WorldEntry, DomainError> {
            unimplemented!()
        }
        async fn upsert_entries_batch(
            &self,
            _: &str,
            _: Vec<WorldEntry>,
        ) -> Result<Vec<WorldEntry>, DomainError> {
            unimplemented!()
        }
        async fn replace_book_entries(
            &self,
            _: &str,
            _: Vec<WorldEntry>,
            _: WorldBookReplaceMode,
        ) -> Result<Vec<WorldEntry>, DomainError> {
            unimplemented!()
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

    fn build_engine(repo: Arc<CountingWorldInfoRepo>) -> WorldInfoEngineService {
        let ios_policy = resolve_ios_policy_activation_report(IosPolicyScope::Ignored, None, None)
            .expect("ignored ios policy");
        let noop = Arc::new(NoopDeps);
        let embedding_service = Arc::new(EmbeddingService::new(
            noop.clone(),
            noop.clone(),
            noop.clone(),
            ios_policy,
        ));
        let tokenization_service = Arc::new(TokenizationService::new(noop.clone()));
        WorldInfoEngineService::new(repo, noop, embedding_service, tokenization_service)
    }

    #[tokio::test]
    async fn begin_compiler_activation_without_outlets_skips_body_reads_and_updates_trace_and_timers()
     {
        let mut local_entry = WorldEntry::new_default("CharLore", 1, 10);
        local_entry.comment = "Citadel".to_string();
        local_entry.content = "Huge lore body that must never be loaded here.".to_string();
        local_entry.sticky = Some(3);
        local_entry.cooldown = Some(4);

        let mut global_entry = WorldEntry::new_default("GlobalLore", 2, 5);
        global_entry.comment = "Law".to_string();
        global_entry.content = "Global rules body.".to_string();
        global_entry.constant = true;

        let mut untouched_entry = WorldEntry::new_default("CharLore", 3, 1);
        untouched_entry.comment = "Sleeping Dragon".to_string();
        untouched_entry.sticky = Some(5);
        untouched_entry.cooldown = Some(6);

        let mut books = HashMap::new();
        books.insert(
            "CharLore".to_string(),
            vec![local_entry.clone(), untouched_entry.clone()],
        );
        books.insert("GlobalLore".to_string(), vec![global_entry.clone()]);
        let repo = Arc::new(CountingWorldInfoRepo::with_books(books));
        let engine = build_engine(Arc::clone(&repo));

        let headers = vec![
            WorldEntryHeader::from_entry(&local_entry),
            WorldEntryHeader::from_entry(&untouched_entry),
            WorldEntryHeader::from_entry(&global_entry),
        ];

        let prev_timed_state = TimedWorldInfoState {
            sticky: BTreeMap::from([("OldBook#99".to_string(), 2), ("Expiring#1".to_string(), 1)]),
            cooldown: BTreeMap::from([("OldBook#88".to_string(), 3)]),
        };

        let request = WorldInfoActivationRequest {
            scoped_books: vec![
                (WorldBookScope::Character, "CharLore".to_string()),
                (WorldBookScope::Global, "GlobalLore".to_string()),
                (WorldBookScope::Global, "CharLore".to_string()), // duplicate ignored
            ],
            scan: GreenLightScanContext {
                timed_state: prev_timed_state.clone(),
                ..Default::default()
            },
            tokenizer_model: String::new(),
            enable_fts: false,
            enable_vector: false,
            enable_graph: false,
            ..Default::default()
        };

        let macros = MacroEngine::default();
        let mut session = engine
            .begin_compiler_activation(&request, &headers, &macros)
            .await
            .expect("begin_compiler_activation succeeds");
        engine
            .admit_pre_preset_outlets(&mut session, &macros, None)
            .await
            .expect("pre-preset outlets no-op succeeds");

        assert_eq!(repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(repo.list_entries_for_books_calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            repo.get_entries_by_keys_calls.load(Ordering::SeqCst),
            0,
            "when no named outlets exist, zero get_entries_by_keys calls are allowed"
        );
        assert!(session.candidates.is_empty());
        assert_eq!(session.compiler_metadata_candidates.len(), 3);
        assert!(
            session
                .compiler_metadata_candidates
                .iter()
                .all(|c| c.entry.content.is_empty() && c.entry.extra_raw_json.is_empty()),
            "metadata candidates must carry 0-byte content and extra_raw_json"
        );

        session.record_compiler_plan_result(
            &[("CharLore".to_string(), 1), ("GlobalLore".to_string(), 2)],
            120,
            2_000,
            vec!["world_compiler: ok".to_string()],
        );
        let result = session.finalize();

        assert!(result.activated_refs.contains("worldinfo:CharLore#1"));
        assert!(result.activated_refs.contains("worldinfo:GlobalLore#2"));
        assert!(!result.activated_refs.contains("worldinfo:CharLore#3"));
        assert_eq!(result.trace.effective_token_budget, 2_000);
        assert_eq!(result.trace.used_tokens, 120);
        let pools = result.trace.pools.expect("pools trace populated");
        assert_eq!(pools.admitted_count, 2);
        assert_eq!(pools.local_dynamic_tokens, 120);
        assert_eq!(pools.global_dynamic_tokens, 0);
        assert_eq!(result.trace.entries.len(), 2);
        assert_eq!(
            result.trace.entries[0].scope,
            Some(WorldInfoTraceScope::Character)
        );
        assert_eq!(
            result.trace.entries[1].scope,
            Some(WorldInfoTraceScope::Global)
        );
        assert_eq!(
            result.trace.entries[1].sources,
            vec![WorldInfoRecallSource::Constant]
        );

        // Timed state: existing timers decrement, admitted non-constant entry starts timers,
        // and unadmitted entry never starts sticky/cooldown.
        assert_eq!(result.next_timed_state.sticky.get("OldBook#99"), Some(&1));
        assert!(!result.next_timed_state.sticky.contains_key("Expiring#1"));
        assert_eq!(result.next_timed_state.cooldown.get("OldBook#88"), Some(&2));
        assert_eq!(result.next_timed_state.sticky.get("CharLore#1"), Some(&3));
        assert_eq!(result.next_timed_state.cooldown.get("CharLore#1"), Some(&4));
        assert!(!result.next_timed_state.sticky.contains_key("CharLore#3"));
        assert!(!result.next_timed_state.cooldown.contains_key("CharLore#3"));

        // Empty admission must start ZERO new timers while still decrementing `prev_timed_state`.
        let mut empty_session = engine
            .begin_compiler_activation(&request, &headers, &macros)
            .await
            .expect("second begin_compiler_activation succeeds");
        empty_session.record_compiler_plan_result(&[], 0, 2_000, Vec::new());
        let empty_result = empty_session.finalize();
        assert!(empty_result.activated_refs.is_empty());
        assert_eq!(
            empty_result.next_timed_state.sticky,
            BTreeMap::from([("OldBook#99".to_string(), 1)])
        );
        assert_eq!(
            empty_result.next_timed_state.cooldown,
            BTreeMap::from([("OldBook#88".to_string(), 2)])
        );
    }

    #[tokio::test]
    async fn begin_compiler_activation_hydrates_only_named_outlets_and_preserves_outlet_semantics()
    {
        let mut regular_entry = WorldEntry::new_default("Lore", 1, 100);
        regular_entry.comment = "Regular Constant".to_string();
        regular_entry.content = "Should never be fetched by begin_compiler_activation.".to_string();
        regular_entry.constant = true;

        let mut disabled_outlet = WorldEntry::new_default("Lore", 2, 90);
        disabled_outlet.position = 7;
        disabled_outlet.outlet_name = "off".to_string();
        disabled_outlet.constant = true;
        disabled_outlet.disabled = true;
        disabled_outlet.content = "Disabled outlet.".to_string();

        let mut const_outlet = WorldEntry::new_default("Lore", 3, 50);
        const_outlet.position = 7;
        const_outlet.outlet_name = "banner".to_string();
        const_outlet.constant = true;
        const_outlet.content = "Banner Content".to_string();

        let mut keyword_outlet = WorldEntry::new_default("Lore", 4, 40);
        keyword_outlet.position = 7;
        keyword_outlet.outlet_name = "status".to_string();
        keyword_outlet.keys = vec!["dragon".to_string()];
        keyword_outlet.sticky = Some(2);
        keyword_outlet.content = "Dragon Alert".to_string();

        let mut forced_outlet = WorldEntry::new_default("Global", 5, 30);
        forced_outlet.position = 7;
        forced_outlet.outlet_name = "rules".to_string();
        forced_outlet.cooldown = Some(3);
        forced_outlet.content = "Forced Rules".to_string();

        let mut books = HashMap::new();
        books.insert(
            "Lore".to_string(),
            vec![
                regular_entry.clone(),
                disabled_outlet.clone(),
                const_outlet.clone(),
                keyword_outlet.clone(),
            ],
        );
        books.insert("Global".to_string(), vec![forced_outlet.clone()]);

        let repo = Arc::new(CountingWorldInfoRepo::with_books(books));
        let engine = build_engine(Arc::clone(&repo));

        let headers = vec![
            WorldEntryHeader::from_entry(&regular_entry),
            WorldEntryHeader::from_entry(&disabled_outlet),
            WorldEntryHeader::from_entry(&const_outlet),
            WorldEntryHeader::from_entry(&keyword_outlet),
            WorldEntryHeader::from_entry(&forced_outlet),
        ];

        let mut forced_refs = HashSet::new();
        forced_refs.insert(("Global".to_string(), "5".to_string()));
        let request = WorldInfoActivationRequest {
            scoped_books: vec![
                (WorldBookScope::Character, "Lore".to_string()),
                (WorldBookScope::Global, "Global".to_string()),
            ],
            scan: GreenLightScanContext {
                messages: vec!["A dragon flew overhead.".to_string()],
                ..Default::default()
            },
            green_light_config: GreenLightConfig {
                forced_refs,
                ..Default::default()
            },
            tokenizer_model: String::new(),
            enable_fts: false,
            enable_vector: false,
            enable_graph: false,
            ..Default::default()
        };

        let macros = MacroEngine::default();
        let mut session = engine
            .begin_compiler_activation(&request, &headers, &macros)
            .await
            .expect("begin_compiler_activation succeeds");
        engine
            .admit_pre_preset_outlets(&mut session, &macros, None)
            .await
            .expect("admit_pre_preset_outlets succeeds");

        assert_eq!(repo.list_entries_calls.load(Ordering::SeqCst), 0);
        assert_eq!(repo.list_entries_for_books_calls.load(Ordering::SeqCst), 0);
        assert_eq!(repo.get_entries_by_keys_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            *repo.last_requested_keys.lock().unwrap(),
            vec![
                ("Lore".to_string(), 3),
                ("Lore".to_string(), 4),
                ("Global".to_string(), 5),
            ],
            "only enabled named position==7 outlets may be hydrated"
        );

        // Passing already-admitted outlet + regular entry must not double-count the outlet.
        session.record_compiler_plan_result(
            &[("Lore".to_string(), 3), ("Lore".to_string(), 1)],
            80,
            2_000,
            Vec::new(),
        );
        let result = session.finalize();

        assert_eq!(
            result.outlets.get("banner").map(String::as_str),
            Some("Banner Content")
        );
        assert_eq!(
            result.outlets.get("status").map(String::as_str),
            Some("Dragon Alert")
        );
        assert_eq!(
            result.outlets.get("rules").map(String::as_str),
            Some("Forced Rules")
        );
        assert!(!result.outlets.contains_key("off"));

        // 3 outlets + 1 compiler regular entry = 4 unique admitted entries.
        assert_eq!(result.activated_refs.len(), 4);
        assert_eq!(result.trace.pools.expect("pools").admitted_count, 4);
        assert_eq!(result.next_timed_state.sticky.get("Lore#4"), Some(&2));
        assert_eq!(result.next_timed_state.cooldown.get("Global#5"), Some(&3));
    }

    #[tokio::test]
    async fn consumed_budget_tokens_counts_non_exempt_outlets_and_preserves_ignore_budget_semantics()
     {
        let mut normal_outlet = WorldEntry::new_default("Lore", 1, 100);
        normal_outlet.position = 7;
        normal_outlet.outlet_name = "hud".to_string();
        normal_outlet.constant = true;
        normal_outlet.ignore_budget = false;
        normal_outlet.content = "Normal HUD outlet".to_string();
        normal_outlet.token_count = 75;

        let mut exempt_outlet = WorldEntry::new_default("Lore", 2, 90);
        exempt_outlet.position = 7;
        exempt_outlet.outlet_name = "protocol".to_string();
        exempt_outlet.constant = true;
        exempt_outlet.ignore_budget = true;
        exempt_outlet.content = "Exempt protocol outlet".to_string();
        exempt_outlet.token_count = 300;

        let mut regular_entry = WorldEntry::new_default("Lore", 3, 50);
        regular_entry.comment = "Regular Constant".to_string();
        regular_entry.constant = true;
        regular_entry.ignore_budget = false;
        regular_entry.content = "Ordinary world entry".to_string();
        regular_entry.token_count = 100;

        let mut books = HashMap::new();
        books.insert(
            "Lore".to_string(),
            vec![
                normal_outlet.clone(),
                exempt_outlet.clone(),
                regular_entry.clone(),
            ],
        );
        let repo = Arc::new(CountingWorldInfoRepo::with_books(books));
        let engine = build_engine(Arc::clone(&repo));

        let headers = vec![
            WorldEntryHeader::from_entry(&normal_outlet),
            WorldEntryHeader::from_entry(&exempt_outlet),
            WorldEntryHeader::from_entry(&regular_entry),
        ];

        // Total WorldInfo budget = 200, safety_ceiling = 50% of 16_384 = 8_192.
        // Exempt outlet (300 tok) exceeds effective_budget (200) but fits safety_ceiling, and
        // must NOT deduct from consumed_budget_tokens() or starve ordinary entries.
        let request = WorldInfoActivationRequest {
            scoped_books: vec![(WorldBookScope::Character, "Lore".to_string())],
            context_limit: 16_384,
            budget_pct: 0.25,
            hard_token_cap: 200,
            tokenizer_model: String::new(),
            enable_fts: false,
            enable_vector: false,
            enable_graph: false,
            ..Default::default()
        };

        let macros = MacroEngine::default();
        let mut session = engine
            .begin_compiler_activation(&request, &headers, &macros)
            .await
            .expect("begin_compiler_activation succeeds");
        engine
            .admit_pre_preset_outlets(&mut session, &macros, None)
            .await
            .expect("admit_pre_preset_outlets succeeds");

        // Only the non-exempt outlet (75 tok) deducts from the shared WorldInfo budget.
        assert_eq!(session.consumed_budget_tokens(), 75);
        // Small exempt outlet (300 tok << safety_ceiling 8_192) must not starve ordinary brief budget.
        assert_eq!(session.remaining_compiler_brief_budget(200, 10_000), 125);

        let total_world_info_budget = 200;
        let brief_tokens = 120;
        session.record_compiler_plan_result(
            &[("Lore".to_string(), 3)],
            brief_tokens,
            total_world_info_budget,
            Vec::new(),
        );
        assert_eq!(session.consumed_budget_tokens(), 75 + brief_tokens);

        let result = session.finalize();
        assert_eq!(result.trace.effective_token_budget, total_world_info_budget);
        assert_eq!(result.trace.used_tokens, 75 + 300 + brief_tokens);
        let pools = result.trace.pools.expect("pools trace populated");
        assert_eq!(pools.outlet_tokens, 75 + 300);
        assert_eq!(pools.local_dynamic_tokens, brief_tokens);

        // Classic mode must follow identical `ignore_budget` semantics: the 300-token exempt
        // outlet must not starve the 100-token ordinary entry out of the 200-token budget
        // (75 normal outlet + 100 ordinary entry = 175 <= 200).
        let classic = engine
            .activate_for_context(&request, &macros)
            .await
            .expect("classic activate_for_context succeeds");
        assert!(classic.outlets.contains_key("hud"));
        assert!(classic.outlets.contains_key("protocol"));
        assert!(
            classic
                .static_constant_entries
                .iter()
                .any(|e| e.entry.uid == 3),
            "exempt outlet must not starve ordinary entry out of effective_budget in classic mode"
        );
        assert_eq!(classic.trace.used_tokens, 75 + 300 + 100);
    }

    #[tokio::test]
    async fn remaining_compiler_brief_budget_enforces_safety_ceiling_for_large_exempt_outlet() {
        let mut large_exempt_outlet = WorldEntry::new_default("Lore", 1, 100);
        large_exempt_outlet.position = 7;
        large_exempt_outlet.outlet_name = "mega_protocol".to_string();
        large_exempt_outlet.constant = true;
        large_exempt_outlet.ignore_budget = true;
        large_exempt_outlet.content = "Large exempt protocol outlet".to_string();
        large_exempt_outlet.token_count = 7_800;

        let mut regular_entry = WorldEntry::new_default("Lore", 2, 50);
        regular_entry.comment = "Regular Constant".to_string();
        regular_entry.constant = true;
        regular_entry.ignore_budget = false;
        regular_entry.content = "Ordinary world entry".to_string();
        regular_entry.token_count = 100;

        let mut books = HashMap::new();
        books.insert(
            "Lore".to_string(),
            vec![large_exempt_outlet.clone(), regular_entry.clone()],
        );
        let repo = Arc::new(CountingWorldInfoRepo::with_books(books));
        let engine = build_engine(Arc::clone(&repo));

        let headers = vec![
            WorldEntryHeader::from_entry(&large_exempt_outlet),
            WorldEntryHeader::from_entry(&regular_entry),
        ];

        // context_limit = 16_384 -> safety_ceiling = 8_192, total_wi_budget = 2_000.
        // Exempt outlet consumes 7_800 tokens (near safety_ceiling = 8_192), leaving only
        // 8_192 - 7_800 = 392 tokens of total safety headroom even though non-exempt used is 0.
        let request = WorldInfoActivationRequest {
            scoped_books: vec![(WorldBookScope::Character, "Lore".to_string())],
            context_limit: 16_384,
            budget_pct: 0.25,
            hard_token_cap: 2_000,
            tokenizer_model: String::new(),
            enable_fts: false,
            enable_vector: false,
            enable_graph: false,
            ..Default::default()
        };

        let macros = MacroEngine::default();
        let mut session = engine
            .begin_compiler_activation(&request, &headers, &macros)
            .await
            .expect("begin_compiler_activation succeeds");
        engine
            .admit_pre_preset_outlets(&mut session, &macros, None)
            .await
            .expect("admit_pre_preset_outlets succeeds");

        assert_eq!(session.consumed_budget_tokens(), 0);
        assert_eq!(session.remaining_compiler_brief_budget(2_000, 10_000), 392);
        assert_eq!(session.remaining_compiler_brief_budget(2_000, 250), 250);
    }

    #[tokio::test]
    async fn record_pre_executed_generate_inject_refs_tracks_only_scoped_enabled_entries_without_double_charging()
     {
        let mut enabled_gen = WorldEntry::new_default("Lore", 10, 100);
        enabled_gen.comment = "[GENERATE:BEFORE] 开场钩子".to_string();
        enabled_gen.sticky = Some(3);
        enabled_gen.cooldown = Some(2);

        let mut disabled_inject = WorldEntry::new_default("Lore", 11, 90);
        disabled_inject.comment = "后置 @INJECT role=system pos=-1".to_string();
        disabled_inject.disabled = true;
        disabled_inject.sticky = Some(4);

        let mut books = HashMap::new();
        books.insert(
            "Lore".to_string(),
            vec![enabled_gen.clone(), disabled_inject.clone()],
        );
        let repo = Arc::new(CountingWorldInfoRepo::with_books(books));
        let engine = build_engine(Arc::clone(&repo));

        let headers = vec![
            WorldEntryHeader::from_entry(&enabled_gen),
            WorldEntryHeader::from_entry(&disabled_inject),
        ];

        let request = WorldInfoActivationRequest {
            scoped_books: vec![(WorldBookScope::Character, "Lore".to_string())],
            context_limit: 8_192,
            budget_pct: 0.25,
            hard_token_cap: 2_000,
            tokenizer_model: String::new(),
            enable_fts: false,
            enable_vector: false,
            enable_graph: false,
            ..Default::default()
        };

        let macros = MacroEngine::default();
        let mut session = engine
            .begin_compiler_activation(&request, &headers, &macros)
            .await
            .expect("begin_compiler_activation succeeds");
        session.record_pre_executed_generate_inject_refs(&[
            ("Lore".to_string(), 10),
            ("Lore".to_string(), 11),      // disabled: must NOT be tracked
            ("OtherBook".to_string(), 99), // out of scope: must NOT be tracked
        ]);
        assert_eq!(session.consumed_budget_tokens(), 0);
        assert!(session.activated_refs().contains("worldinfo:Lore#10"));
        assert!(!session.activated_refs().contains("worldinfo:Lore#11"));
        assert!(!session.activated_refs().contains("worldinfo:OtherBook#99"));

        let result = session.finalize();
        assert_eq!(result.trace.used_tokens, 0);
        assert!(result.activated_refs.contains("worldinfo:Lore#10"));
        assert!(!result.activated_refs.contains("worldinfo:Lore#11"));
        assert_eq!(result.next_timed_state.sticky.get("Lore#10"), Some(&3));
        assert_eq!(result.next_timed_state.cooldown.get("Lore#10"), Some(&2));
        assert!(!result.next_timed_state.sticky.contains_key("Lore#11"));
    }
}
