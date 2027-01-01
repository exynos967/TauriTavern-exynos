//! Bounded local semantic dependency closure over compiled `world_ir_dependencies` edges.
//!
//! Runs at the end of Step 1 (`retrieve_and_score_candidates`) so BOTH `CompilerLocal` and
//! `CompilerLlm` deterministically resolve high-confidence positive multi-hop chains
//! (`polarity == Positive`, `confidence >= 0.72`, `activation_confidence >= 0.72`) in O(H)
//! unit-filtered, scope-aware indexed SQLite lookups with zero LLM calls, while strictly
//! preserving unit-to-unit isolation, polarity suppression, native activation guards, dynamic EJS
//! safety, mutual-exclusivity arbitration, and turn token headroom.

use std::collections::{BTreeSet, HashMap, HashSet};

use crate::errors::ApplicationError;
use tt_domain::models::world_info::WorldBookScope;
use tt_domain::models::world_info::compiler::{
    CompiledDependencyEdge, CompiledEntryRecord, CompiledUnit, ConditionalEdgeStatus,
    DEPENDENCY_CLOSURE_HIGH_CONFIDENCE, DEPENDENCY_UNCERTAIN_MIN_CONFIDENCE, DependencyRelation,
    EntryAudience, EntrySemanticRole, WORLD_IR_VERSION, compute_scope_hash, has_dynamic_ejs_logic,
    normalize_entity_token, split_compound_world_key, strip_acu_meta_comment,
};
use tt_ports::repositories::world_info_repository::WorldEntryHeader;

use super::super::WorldCompilerService;
use super::super::llm_client::{sanitize_error_for_log, sanitize_text_for_log};
use super::admission::{
    DYNAMIC_EJS_RUNTIME_MARKER, is_candidate_admissible,
    is_candidate_admissible_with_agent_disambiguation,
};
use super::retrieval::{
    CandidateEval, CandidateReason, EntryKey, IndexedRetrievalState, UncertainDependencyHint,
    apply_ambiguous_only_router_guard, effective_exclusive_group,
    evaluate_router_lookup_unit_candidate, header_looks_sensory, is_pinned_turn_contract,
};
use super::signals::{
    CJK_STOP_NGRAMS, QuerySignals, TurnContinuityMode, is_cjk_char, matches_cue_at,
};
use super::{PlannedWorldContextRequest, WorldCompilerTurnTrace};

const MAX_CLOSURE_DEPTH: usize = 4;
const MAX_CLOSURE_ENTRIES: usize = 12;
const MAX_CLOSURE_UNITS_PER_ENTRY: usize = 4;
const MAX_AMBIGUOUS_HINT_SOURCE_UNITS: usize = super::retrieval::BASE_CANDIDATE_SLATE_CAP;
const MAX_SUPPRESSED_EDGE_DIAGNOSTICS: usize = 16;
pub(super) const CLOSURE_HOP_INITIAL_LIMIT: usize = 64;
pub(super) const CLOSURE_HOP_MAX_SCAN_LIMIT: usize = 256;
pub(super) const CLOSURE_PROBE_INITIAL_LIMIT: usize = 16;
pub(super) const CLOSURE_PROBE_MAX_SCAN_LIMIT: usize = 128;

type UnitKey = (String, i64, String);
type TargetDedupKey = (String, i64, String);
type UncertainDedupKey = (String, i64, String, String, i64, String);
type SuppressedDedupKey = (String, i64, String, String, i64, String, DependencyRelation);

struct DependencyScanBatch {
    edges: Vec<CompiledDependencyEdge>,
    saturated: bool,
}

fn unique_frontier_entries(frontier_units: &[UnitKey]) -> Vec<EntryKey> {
    let mut seen = HashSet::<(&str, i64)>::new();
    let mut entries = Vec::<EntryKey>::new();
    for (book, uid, _) in frontier_units {
        if seen.insert((book.as_str(), *uid)) {
            entries.push((book.clone(), *uid));
        }
    }
    entries
}

async fn fetch_dependencies_with_saturation(
    service: &WorldCompilerService,
    frontier_entries: &[EntryKey],
    frontier_units: &[UnitKey],
    active_scope_hash: &str,
    limit: usize,
) -> Result<DependencyScanBatch, ApplicationError> {
    let mut edges = service
        .world_compiler_repository()
        .list_compiled_dependencies_for_sources_in_scope(
            frontier_entries,
            Some(frontier_units),
            active_scope_hash,
            limit.saturating_add(1),
        )
        .await
        .map_err(ApplicationError::from)?;
    let saturated = edges.len() > limit;
    if saturated {
        edges.truncate(limit);
    }
    Ok(DependencyScanBatch { edges, saturated })
}

fn filter_and_sort_dependency_edges(
    raw_edges: Vec<CompiledDependencyEdge>,
    frontier_units: &[UnitKey],
) -> Vec<CompiledDependencyEdge> {
    let frontier_unit_set: HashSet<(&str, i64, &str)> = frontier_units
        .iter()
        .map(|(book, uid, unit_id)| (book.as_str(), *uid, unit_id.as_str()))
        .collect();
    let mut sorted: Vec<CompiledDependencyEdge> = raw_edges
        .into_iter()
        .filter(|e| {
            e.confidence.is_finite()
                && e.activation_confidence.is_finite()
                && (e.is_suppressed_in_closure()
                    || e.confidence >= DEPENDENCY_UNCERTAIN_MIN_CONFIDENCE)
                && (e.source_unit_id.is_empty()
                    || frontier_unit_set.contains(&(
                        e.source_book.as_str(),
                        e.source_uid,
                        e.source_unit_id.as_str(),
                    )))
        })
        .collect();
    sorted.sort_by(|a, b| {
        b.is_auto_expandable_in_closure()
            .cmp(&a.is_auto_expandable_in_closure())
            .then_with(|| b.confidence.total_cmp(&a.confidence))
            .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
            .then_with(|| a.target_book.cmp(&b.target_book))
            .then_with(|| a.target_uid.cmp(&b.target_uid))
            .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
            .then_with(|| a.source_book.cmp(&b.source_book))
            .then_with(|| a.source_uid.cmp(&b.source_uid))
            .then_with(|| a.source_unit_id.cmp(&b.source_unit_id))
    });
    sorted
}

fn is_self_loop(edge: &CompiledDependencyEdge) -> bool {
    edge.source_book == edge.target_book
        && edge.source_uid == edge.target_uid
        && (edge.target_unit_id.is_empty() || edge.target_unit_id == edge.source_unit_id)
}

fn is_edge_target_visited(
    edge: &CompiledDependencyEdge,
    visited_units: &HashSet<UnitKey>,
    visited_entries: &HashSet<EntryKey>,
    blocked_entries: &HashSet<EntryKey>,
) -> bool {
    let target_key = (edge.target_book.clone(), edge.target_uid);
    if blocked_entries.contains(&target_key) {
        return true;
    }
    if edge.target_unit_id.is_empty() {
        visited_entries.contains(&target_key)
    } else {
        let target_unit_key = (
            edge.target_book.clone(),
            edge.target_uid,
            edge.target_unit_id.clone(),
        );
        visited_units.contains(&target_unit_key)
    }
}

fn uncertain_edge_reason(edge: &CompiledDependencyEdge) -> &'static str {
    if edge.confidence < DEPENDENCY_CLOSURE_HIGH_CONFIDENCE {
        "low_confidence"
    } else if !edge.activation_condition.trim().is_empty() {
        "conditional_activation"
    } else {
        "uncertain_activation"
    }
}

/// Lightweight LIFO incremental undo log that makes speculative conditional edge expansion
/// cancel-safe and transactional without cloning the full `IndexedRetrievalState`.
#[derive(Debug)]
pub(super) struct ConditionalExpansionUndoLog {
    ops: Vec<ConditionalExpansionUndoOp>,
    prev_trace_hops: usize,
    prev_trace_entries_added: usize,
    prev_trace_suppressed_edges: usize,
    prev_trace_uncertain_edges: usize,
    prev_trace_candidate_unit_count: usize,
    prev_trace_cond_evaluated: usize,
    prev_trace_cond_satisfied: usize,
}

#[derive(Debug)]
enum ConditionalExpansionUndoOp {
    PopSlate,
    RestoreSlateSlot {
        idx: usize,
        prev: CandidateEval,
    },
    RestoreCandidateById {
        unit_id: String,
        prev: Option<CandidateEval>,
    },
    RestoreUnitIdsByEntry {
        key: EntryKey,
        prev: Option<Vec<String>>,
    },
    RestoreEntryTotalTokens {
        key: EntryKey,
        prev: Option<usize>,
    },
    RemoveClosureAddedEntry(EntryKey),
    RestoreResolvedMention {
        key: (EntryKey, String),
        prev: Option<EntryKey>,
    },
    RemoveSuppressedMention((String, i64, String, String)),
    PopUncertainHint,
    RestoreClosureTruncated(bool),
}

impl ConditionalExpansionUndoLog {
    pub(super) fn begin(trace: &WorldCompilerTurnTrace) -> Self {
        Self {
            ops: Vec::new(),
            prev_trace_hops: trace.dependency_closure_hops,
            prev_trace_entries_added: trace.dependency_closure_entries_added,
            prev_trace_suppressed_edges: trace.dependency_closure_suppressed_edges,
            prev_trace_uncertain_edges: trace.uncertain_dependency_edges_count,
            prev_trace_candidate_unit_count: trace.candidate_unit_count,
            prev_trace_cond_evaluated: trace.conditional_edges_evaluated,
            prev_trace_cond_satisfied: trace.conditional_edges_satisfied,
        }
    }

    pub(super) fn checkpoint(&self) -> usize {
        self.ops.len()
    }

    /// Extracts the newly added `closure_added_entries` and the earliest pre-expansion snapshot
    /// of any existing candidate overwritten since `checkpoint`, so later `finish` veto or
    /// failure rollback can undo speculative conditional promotions even when the target was
    /// already present in `candidate_slate` (e.g. via prior `search_units`).
    pub(super) fn extract_delta_since(
        &self,
        checkpoint: usize,
    ) -> (Vec<EntryKey>, HashMap<String, CandidateEval>) {
        let mut added_closure_entries = Vec::<EntryKey>::new();
        let mut seen_added = HashSet::<EntryKey>::new();
        let mut overwritten_candidates = HashMap::<String, CandidateEval>::new();
        for op in self.ops.iter().skip(checkpoint) {
            match op {
                ConditionalExpansionUndoOp::RemoveClosureAddedEntry(key) => {
                    if seen_added.insert(key.clone()) {
                        added_closure_entries.push(key.clone());
                    }
                }
                ConditionalExpansionUndoOp::RestoreCandidateById {
                    unit_id,
                    prev: Some(old),
                } => {
                    overwritten_candidates
                        .entry(unit_id.clone())
                        .or_insert_with(|| old.clone());
                }
                _ => {}
            }
        }
        (added_closure_entries, overwritten_candidates)
    }

    pub(super) fn rollback_to(&mut self, checkpoint: usize, state: &mut IndexedRetrievalState) {
        while self.ops.len() > checkpoint {
            let Some(op) = self.ops.pop() else {
                break;
            };
            match op {
                ConditionalExpansionUndoOp::PopSlate => {
                    state.candidate_slate.pop();
                }
                ConditionalExpansionUndoOp::RestoreSlateSlot { idx, prev } => {
                    if let Some(slot) = state.candidate_slate.get_mut(idx) {
                        *slot = prev;
                    }
                }
                ConditionalExpansionUndoOp::RestoreCandidateById { unit_id, prev } => match prev {
                    Some(old) => {
                        state.candidates_by_id.insert(unit_id, old);
                    }
                    None => {
                        state.candidates_by_id.remove(&unit_id);
                    }
                },
                ConditionalExpansionUndoOp::RestoreUnitIdsByEntry { key, prev } => match prev {
                    Some(old) => {
                        state.unit_ids_by_entry.insert(key, old);
                    }
                    None => {
                        state.unit_ids_by_entry.remove(&key);
                    }
                },
                ConditionalExpansionUndoOp::RestoreEntryTotalTokens { key, prev } => match prev {
                    Some(old) => {
                        state.entry_total_tokens_by_key.insert(key, old);
                    }
                    None => {
                        state.entry_total_tokens_by_key.remove(&key);
                    }
                },
                ConditionalExpansionUndoOp::RemoveClosureAddedEntry(key) => {
                    state.closure_added_entries.remove(&key);
                }
                ConditionalExpansionUndoOp::RestoreResolvedMention { key, prev } => match prev {
                    Some(old) => {
                        state.resolved_closure_mentions.insert(key, old);
                    }
                    None => {
                        state.resolved_closure_mentions.remove(&key);
                    }
                },
                ConditionalExpansionUndoOp::RemoveSuppressedMention(key) => {
                    state.suppressed_closure_mentions.remove(&key);
                }
                ConditionalExpansionUndoOp::PopUncertainHint => {
                    state.uncertain_dependency_hints.pop();
                }
                ConditionalExpansionUndoOp::RestoreClosureTruncated(prev) => {
                    state.closure_truncated = prev;
                }
            }
        }
    }

    pub(super) fn rollback_all(
        mut self,
        state: &mut IndexedRetrievalState,
        trace: &mut WorldCompilerTurnTrace,
    ) {
        self.rollback_to(0, state);
        trace.dependency_closure_hops = self.prev_trace_hops;
        trace.dependency_closure_entries_added = self.prev_trace_entries_added;
        trace.dependency_closure_suppressed_edges = self.prev_trace_suppressed_edges;
        trace.uncertain_dependency_edges_count = self.prev_trace_uncertain_edges;
        trace.candidate_unit_count = self.prev_trace_candidate_unit_count;
        trace.conditional_edges_evaluated = self.prev_trace_cond_evaluated;
        trace.conditional_edges_satisfied = self.prev_trace_cond_satisfied;
    }

    fn record_closure_truncated(&mut self, state: &IndexedRetrievalState) {
        if !state.closure_truncated {
            self.ops
                .push(ConditionalExpansionUndoOp::RestoreClosureTruncated(false));
        }
    }
}

fn record_suppressed_edge(
    edge: &CompiledDependencyEdge,
    seen_suppressed: &mut HashSet<SuppressedDedupKey>,
    suppressed_diag_count: &mut usize,
    state: &mut IndexedRetrievalState,
    undo_log: Option<&mut ConditionalExpansionUndoLog>,
    trace: &mut WorldCompilerTurnTrace,
) {
    let key = (
        edge.source_book.clone(),
        edge.source_uid,
        edge.source_unit_id.clone(),
        edge.target_book.clone(),
        edge.target_uid,
        edge.target_unit_id.clone(),
        edge.relation,
    );
    if seen_suppressed.insert(key) {
        let mention_norm = normalize_entity_token(&edge.matched_mention);
        if !mention_norm.is_empty() {
            let suppressed_key = (
                edge.source_book.clone(),
                edge.source_uid,
                edge.source_unit_id.clone(),
                mention_norm,
            );
            if state
                .suppressed_closure_mentions
                .insert(suppressed_key.clone())
                && let Some(undo) = undo_log
            {
                undo.ops
                    .push(ConditionalExpansionUndoOp::RemoveSuppressedMention(
                        suppressed_key,
                    ));
            }
        }
        if *suppressed_diag_count < MAX_SUPPRESSED_EDGE_DIAGNOSTICS {
            *suppressed_diag_count += 1;
            let target_desc = if edge.target_unit_id.is_empty() {
                format!("{}#{}", edge.target_book, edge.target_uid)
            } else {
                edge.target_unit_id.clone()
            };
            trace.diagnostics.push(format!(
                "closure: suppressed_edge={}#{}->{} (rel={}, polarity={})",
                edge.source_book,
                edge.source_uid,
                target_desc,
                edge.relation.as_str(),
                edge.polarity.as_str(),
            ));
        }
    }
}

fn is_eligible_unvisited_target(
    target_key: &EntryKey,
    state: &IndexedRetrievalState,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    sensory_manifest_books: &HashSet<String>,
) -> bool {
    if !book_scope_by_name.contains_key(&target_key.0) {
        return false;
    }
    let Some(header) = state.header_by_key.get(target_key) else {
        return false;
    };
    if header.disabled || state.ineligible_entries.contains(target_key) {
        return false;
    }
    if header_looks_sensory(header, sensory_manifest_books)
        && !state.focused_sensory_books.contains(&header.book_name)
    {
        return false;
    }
    true
}

/// Runs bounded `LIMIT + 1` saturation-aware continuation probing on an unprobed unit frontier
/// after stopping at `MAX_CLOSURE_DEPTH` or `MAX_CLOSURE_ENTRIES`. Suppressed edges are ignored;
/// only non-suppressed auto-expandable edges targeting unvisited eligible units (or exhausting
/// `CLOSURE_PROBE_MAX_SCAN_LIMIT` while saturated) set `closure_truncated = true` so the
/// sufficiency gate never falsely claims `local_dependency_closure_complete`.
#[allow(clippy::too_many_arguments)]
async fn probe_truncated_frontier(
    service: &WorldCompilerService,
    frontier_units: &[UnitKey],
    active_scope_hash: &str,
    visited_units: &HashSet<UnitKey>,
    visited_entries: &HashSet<EntryKey>,
    blocked_entries: &HashSet<EntryKey>,
    state: &mut IndexedRetrievalState,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    sensory_manifest_books: &HashSet<String>,
    truncation_reason: &'static str,
    seen_uncertain: &mut HashSet<UncertainDedupKey>,
    seen_suppressed: &mut HashSet<SuppressedDedupKey>,
    suppressed_diag_count: &mut usize,
    trace: &mut WorldCompilerTurnTrace,
) {
    let frontier_entries = unique_frontier_entries(frontier_units);
    if frontier_entries.is_empty() {
        return;
    }

    let mut current_limit = CLOSURE_PROBE_INITIAL_LIMIT;
    let mut seen_probe_targets = HashSet::<TargetDedupKey>::new();
    let mut seen_probe_conditional_edges = HashSet::<UncertainDedupKey>::new();
    let mut queried_missing_entries = HashSet::<EntryKey>::new();

    loop {
        let batch = match fetch_dependencies_with_saturation(
            service,
            &frontier_entries,
            frontier_units,
            active_scope_hash,
            current_limit,
        )
        .await
        {
            Ok(batch) => batch,
            Err(err) => {
                let safe_err = sanitize_error_for_log(&err);
                state.closure_truncated = true;
                trace.diagnostics.push(format!(
                    "planner closure_truncation_probe_error: {safe_err}"
                ));
                return;
            }
        };

        let sorted_probe = filter_and_sort_dependency_edges(batch.edges, frontier_units);
        let mut candidate_probe_auto_edges = Vec::<CompiledDependencyEdge>::new();
        let mut candidate_probe_uncertain_edges = Vec::<CompiledDependencyEdge>::new();
        let mut missing_probe_entries = Vec::<EntryKey>::new();

        for edge in sorted_probe {
            if !book_scope_by_name.contains_key(&edge.target_book) || is_self_loop(&edge) {
                continue;
            }
            if edge.is_suppressed_in_closure() {
                record_suppressed_edge(
                    &edge,
                    seen_suppressed,
                    suppressed_diag_count,
                    state,
                    None,
                    trace,
                );
                continue;
            }
            if is_edge_target_visited(&edge, visited_units, visited_entries, blocked_entries) {
                continue;
            }
            let target_key = (edge.target_book.clone(), edge.target_uid);
            if !is_eligible_unvisited_target(
                &target_key,
                state,
                book_scope_by_name,
                sensory_manifest_books,
            ) {
                continue;
            }

            let target_dedup_key = (
                edge.target_book.clone(),
                edge.target_uid,
                edge.target_unit_id.clone(),
            );
            if edge.is_auto_expandable_in_closure() {
                if !seen_probe_targets.insert(target_dedup_key) {
                    continue;
                }
                if state.use_coarse_prefilter
                    && !state.fg_entries.contains_key(&target_key)
                    && queried_missing_entries.insert(target_key.clone())
                {
                    missing_probe_entries.push(target_key);
                }
                candidate_probe_auto_edges.push(edge);
            } else if edge.is_conditional_positive() || edge.is_uncertain_for_agent() {
                if seen_probe_targets.contains(&target_dedup_key) {
                    continue;
                }
                let edge_dedup_key: UncertainDedupKey = (
                    edge.source_book.clone(),
                    edge.source_uid,
                    edge.source_unit_id.clone(),
                    edge.target_book.clone(),
                    edge.target_uid,
                    edge.target_unit_id.clone(),
                );
                if !seen_probe_conditional_edges.insert(edge_dedup_key) {
                    continue;
                }
                if state.use_coarse_prefilter
                    && !state.fg_entries.contains_key(&target_key)
                    && queried_missing_entries.insert(target_key.clone())
                {
                    missing_probe_entries.push(target_key);
                }
                candidate_probe_uncertain_edges.push(edge);
            }
        }

        if !missing_probe_entries.is_empty() {
            match service
                .world_compiler_repository()
                .list_compiled_entries_for_keys(&missing_probe_entries)
                .await
            {
                Ok(fetched) => {
                    for rec in fetched {
                        let key = (rec.book_name.clone(), rec.uid);
                        if let Some(header) = state.header_by_key.get(&key)
                            && is_valid_closure_entry_record(
                                &rec,
                                header,
                                &state.mandatory_active_entries,
                            )
                        {
                            state.fg_entries.insert(key, rec);
                        }
                    }
                }
                Err(err) => {
                    let safe_err = sanitize_error_for_log(&ApplicationError::from(err));
                    state.closure_truncated = true;
                    trace.diagnostics.push(format!(
                        "planner closure_truncation_probe_entries_error: {safe_err}"
                    ));
                    return;
                }
            }
        }

        let mut found_valid = false;
        for edge in candidate_probe_auto_edges {
            let target_key = (edge.target_book.clone(), edge.target_uid);
            let Some(header) = state.header_by_key.get(&target_key) else {
                continue;
            };
            let Some(rec) = state.fg_entries.get(&target_key) else {
                continue;
            };
            if !is_valid_closure_entry_record(rec, header, &state.mandatory_active_entries) {
                continue;
            }
            state.closure_truncated = true;
            found_valid = true;
            push_uncertain_hint_unique(
                edge,
                truncation_reason,
                seen_uncertain,
                &mut state.uncertain_dependency_hints,
            );
        }

        for edge in candidate_probe_uncertain_edges {
            let target_key = (edge.target_book.clone(), edge.target_uid);
            let Some(header) = state.header_by_key.get(&target_key) else {
                continue;
            };
            let Some(rec) = state.fg_entries.get(&target_key) else {
                continue;
            };
            if !is_valid_closure_entry_record(rec, header, &state.mandatory_active_entries) {
                continue;
            }
            let reason = uncertain_edge_reason(&edge);
            push_uncertain_hint_unique(
                edge,
                reason,
                seen_uncertain,
                &mut state.uncertain_dependency_hints,
            );
        }

        if found_valid || !batch.saturated {
            return;
        }
        if current_limit >= CLOSURE_PROBE_MAX_SCAN_LIMIT {
            state.closure_truncated = true;
            trace
                .diagnostics
                .push("closure: probe_scan_saturated".to_string());
            return;
        }
        current_limit = current_limit
            .saturating_mul(2)
            .min(CLOSURE_PROBE_MAX_SCAN_LIMIT);
    }
}

/// Returns `true` when a presented `AMBIGUOUS_KEY_QUARANTINED` candidate matched a shared
/// inherently specific keyword (not a single-char/generic stop-word bomb) and passes every
/// non-ambiguity hard admission constraint, making it eligible to emit bounded dependency hints
/// for a live Agent to adjudicate (NEVER auto-expanded and NEVER enabled in local/fallback mode).
fn is_agent_hintable_shared_ambiguous_source(
    cand: &CandidateEval,
    state: &IndexedRetrievalState,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    sensory_manifest_books: &HashSet<String>,
) -> bool {
    if !cand.is_shared_specific_ambiguous() {
        return false;
    }
    let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
    if state.ineligible_entries.contains(&entry_key) {
        return false;
    }
    if is_candidate_admissible_with_agent_disambiguation(cand, &state.focused_sensory_books, true)
        .is_err()
    {
        return false;
    }
    if let Some(header) = state.header_by_key.get(&entry_key)
        && (header.disabled
            || (header_looks_sensory(header, sensory_manifest_books)
                && !state.focused_sensory_books.contains(&header.book_name)))
    {
        return false;
    }
    if cand.is_sensory_skill() && !state.focused_sensory_books.contains(&cand.unit.book_name) {
        return false;
    }
    if is_pinned_turn_contract(
        &cand.unit,
        cand.source_constant,
        cand.entry_total_tokens,
        book_scope_by_name,
    ) {
        return false;
    }
    true
}

/// Performs a single bounded outgoing-edge lookup for presented shared-specific-key ambiguous
/// sources so a live Agent can inspect and adjudicate their conditional/dependency hints without
/// EVER auto-expanding them or weakening local/fallback isolation.
#[allow(clippy::too_many_arguments)]
async fn collect_ambiguous_source_hints_for_agent(
    service: &WorldCompilerService,
    state: &mut IndexedRetrievalState,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    sensory_manifest_books: &HashSet<String>,
    active_scope_hash: &str,
    visited_units: &HashSet<UnitKey>,
    visited_entries: &HashSet<EntryKey>,
    blocked_entries: &HashSet<EntryKey>,
    seen_uncertain: &mut HashSet<UncertainDedupKey>,
    seen_suppressed: &mut HashSet<SuppressedDedupKey>,
    suppressed_diag_count: &mut usize,
    trace: &mut WorldCompilerTurnTrace,
) -> Result<(), ApplicationError> {
    let mut ranked_sources: Vec<(f32, UnitKey)> = state
        .candidate_slate
        .iter()
        .filter(|cand| {
            is_agent_hintable_shared_ambiguous_source(
                cand,
                state,
                book_scope_by_name,
                sensory_manifest_books,
            )
        })
        .map(|cand| {
            (
                if cand.score.is_finite() {
                    cand.score
                } else {
                    0.0
                },
                (
                    cand.unit.book_name.clone(),
                    cand.unit.uid,
                    cand.unit.unit_id.clone(),
                ),
            )
        })
        .collect();
    if ranked_sources.is_empty() {
        return Ok(());
    }
    ranked_sources.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.0.cmp(&b.1.0))
            .then_with(|| a.1.1.cmp(&b.1.1))
            .then_with(|| a.1.2.cmp(&b.1.2))
    });
    ranked_sources.truncate(MAX_AMBIGUOUS_HINT_SOURCE_UNITS);

    let mut source_units = Vec::<UnitKey>::with_capacity(ranked_sources.len());
    let mut seen_source_units = HashSet::<UnitKey>::new();
    for (_, uk) in ranked_sources {
        if seen_source_units.insert(uk.clone()) {
            source_units.push(uk);
        }
    }
    let source_entries = unique_frontier_entries(&source_units);
    if source_entries.is_empty() {
        return Ok(());
    }

    let batch = match fetch_dependencies_with_saturation(
        service,
        &source_entries,
        &source_units,
        active_scope_hash,
        CLOSURE_HOP_INITIAL_LIMIT,
    )
    .await
    {
        Ok(batch) => batch,
        Err(err) => {
            let safe_err = sanitize_error_for_log(&err);
            state.closure_truncated = true;
            trace
                .diagnostics
                .push(format!("planner ambiguous_source_hints_error: {safe_err}"));
            return Ok(());
        }
    };
    if batch.saturated {
        state.closure_truncated = true;
        trace
            .diagnostics
            .push("closure: ambiguous_source_hints_saturated".to_string());
    }
    if batch.edges.is_empty() {
        return Ok(());
    }

    let sorted_edges = filter_and_sort_dependency_edges(batch.edges, &source_units);
    let mut candidate_hint_edges = Vec::<(CompiledDependencyEdge, &'static str)>::new();
    for edge in sorted_edges {
        if !book_scope_by_name.contains_key(&edge.target_book) || is_self_loop(&edge) {
            continue;
        }
        if edge.is_suppressed_in_closure() {
            record_suppressed_edge(
                &edge,
                seen_suppressed,
                suppressed_diag_count,
                state,
                None,
                trace,
            );
            continue;
        }
        if is_edge_target_visited(&edge, visited_units, visited_entries, blocked_entries) {
            continue;
        }
        let target_key = (edge.target_book.clone(), edge.target_uid);
        if !is_eligible_unvisited_target(
            &target_key,
            state,
            book_scope_by_name,
            sensory_manifest_books,
        ) {
            continue;
        }
        let reason = if edge.is_conditional_positive() {
            "conditional_activation"
        } else if edge.is_auto_expandable_in_closure() {
            "ambiguous_source_dependency"
        } else if edge.is_uncertain_for_agent() {
            uncertain_edge_reason(&edge)
        } else {
            continue;
        };
        candidate_hint_edges.push((edge, reason));
    }

    if candidate_hint_edges.is_empty() {
        return Ok(());
    }

    if state.use_coarse_prefilter {
        let edges_only: Vec<CompiledDependencyEdge> = candidate_hint_edges
            .iter()
            .map(|(edge, _)| edge.clone())
            .collect();
        hydrate_missing_closure_entries(service, &edges_only, state).await?;
    }

    for (edge, reason) in candidate_hint_edges {
        let target_key = (edge.target_book.clone(), edge.target_uid);
        let Some(header) = state.header_by_key.get(&target_key) else {
            continue;
        };
        let Some(rec) = state.fg_entries.get(&target_key) else {
            continue;
        };
        if !is_valid_closure_entry_record(rec, header, &state.mandatory_active_entries) {
            continue;
        }
        push_uncertain_hint_unique(
            edge,
            reason,
            seen_uncertain,
            &mut state.uncertain_dependency_hints,
        );
    }

    Ok(())
}

fn is_grounded_closure_seed(
    cand: &CandidateEval,
    state: &IndexedRetrievalState,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    sensory_manifest_books: &HashSet<String>,
) -> bool {
    let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
    if state.ineligible_entries.contains(&entry_key) {
        return false;
    }
    if cand.is_quarantined_ambiguous() {
        return false;
    }
    if is_candidate_admissible(cand, &state.focused_sensory_books).is_err() {
        return false;
    }
    if let Some(header) = state.header_by_key.get(&entry_key)
        && (header.disabled
            || (header_looks_sensory(header, sensory_manifest_books)
                && !state.focused_sensory_books.contains(&header.book_name)))
    {
        return false;
    }
    if cand.is_sensory_skill() && !state.focused_sensory_books.contains(&cand.unit.book_name) {
        return false;
    }

    // Never seed closure from pinned constant turn contracts unless explicitly turn-grounded.
    if is_pinned_turn_contract(
        &cand.unit,
        cand.source_constant,
        cand.entry_total_tokens,
        book_scope_by_name,
    ) && !cand.source_mandatory_active
        && !cand.has_reason(CandidateReason::ExactKey)
        && cand.lexical_evidence < 0.90
    {
        return false;
    }

    // Skip ungrounded `constant` blue-light padding.
    if cand.source_constant && !cand.source_mandatory_active {
        return cand.has_reason(CandidateReason::ExactKey)
            || cand.lexical_evidence >= 0.90
            || cand.has_anchor_overlap
            || cand.source_contract_referenced;
    }

    cand.source_mandatory_active
        || cand.has_reason(CandidateReason::ExactKey)
        || cand.lexical_evidence >= 0.75
        || cand.has_anchor_overlap
        || cand.source_contract_referenced
        || cand.ppr_score >= 0.04
}

fn is_valid_closure_entry_record(
    rec: &CompiledEntryRecord,
    header: &WorldEntryHeader,
    mandatory_active_entries: &HashSet<EntryKey>,
) -> bool {
    let key = (rec.book_name.clone(), rec.uid);
    rec.audience == EntryAudience::Foreground
        && rec.role_kind != EntrySemanticRole::AssetComponent
        && rec.ir_version == WORLD_IR_VERSION
        && (header.content_sha256.is_empty() || rec.content_sha256 == header.content_sha256)
        && (rec.guarded_external_predicate.is_none() || mandatory_active_entries.contains(&key))
}

fn push_uncertain_hint_unique(
    edge: CompiledDependencyEdge,
    reason: &'static str,
    seen_uncertain: &mut HashSet<UncertainDedupKey>,
    uncertain_hints: &mut Vec<UncertainDependencyHint>,
) {
    let key = (
        edge.source_book.clone(),
        edge.source_uid,
        edge.source_unit_id.clone(),
        edge.target_book.clone(),
        edge.target_uid,
        edge.target_unit_id.clone(),
    );
    if seen_uncertain.insert(key) {
        uncertain_hints.push(UncertainDependencyHint { edge, reason });
    }
}

fn record_resolved_mention(
    edge: &CompiledDependencyEdge,
    target_key: &EntryKey,
    resolved_closure_mentions: &mut HashMap<(EntryKey, String), EntryKey>,
    undo_log: Option<&mut ConditionalExpansionUndoLog>,
) {
    let mention_norm = normalize_entity_token(&edge.matched_mention);
    if !mention_norm.is_empty() {
        let mention_key = ((edge.source_book.clone(), edge.source_uid), mention_norm);
        let prev = resolved_closure_mentions.insert(mention_key.clone(), target_key.clone());
        if let Some(undo) = undo_log {
            undo.ops
                .push(ConditionalExpansionUndoOp::RestoreResolvedMention {
                    key: mention_key,
                    prev,
                });
        }
    }
}

fn collect_existing_entry_units(
    target_key: &EntryKey,
    state: &IndexedRetrievalState,
    header: &WorldEntryHeader,
    rec: &CompiledEntryRecord,
) -> Vec<CompiledUnit> {
    let mut units = Vec::<CompiledUnit>::new();
    let mut seen_ids = HashSet::<String>::new();

    if let Some(indices) = state.raw_units_by_entry.get(target_key) {
        for &idx in indices {
            if let Some(u) = state.raw_fg_units.get(idx)
                && u.content_sha256 == rec.content_sha256
                && (header.content_sha256.is_empty() || u.content_sha256 == header.content_sha256)
                && seen_ids.insert(u.unit_id.clone())
            {
                units.push(u.clone());
            }
        }
    }

    if units.is_empty()
        && let Some(unit_ids) = state.unit_ids_by_entry.get(target_key)
    {
        for unit_id in unit_ids {
            if let Some(cand) = state.candidates_by_id.get(unit_id)
                && cand.unit.content_sha256 == rec.content_sha256
                && (header.content_sha256.is_empty()
                    || cand.unit.content_sha256 == header.content_sha256)
                && seen_ids.insert(cand.unit.unit_id.clone())
            {
                units.push(cand.unit.clone());
            }
        }
    }

    if units.is_empty() {
        for u in &state.raw_fg_units {
            if u.book_name == target_key.0
                && u.uid == target_key.1
                && u.content_sha256 == rec.content_sha256
                && (header.content_sha256.is_empty() || u.content_sha256 == header.content_sha256)
                && seen_ids.insert(u.unit_id.clone())
            {
                units.push(u.clone());
            }
        }
    }

    units
}

fn collect_entry_exclusive_groups(
    entry_key: &EntryKey,
    units: &[CompiledUnit],
    state: &IndexedRetrievalState,
) -> Vec<String> {
    let mut groups = Vec::<String>::new();
    if let Some(auth_groups) = state.exclusivity_index.entry_groups.get(entry_key) {
        for group in auth_groups {
            if !groups.contains(group) {
                groups.push(group.clone());
            }
        }
    }
    let header = state.header_by_key.get(entry_key);
    for unit in units {
        let group = effective_exclusive_group(unit, header);
        if !group.is_empty() && !groups.iter().any(|g| g == group) {
            groups.push(group.to_string());
        }
    }
    groups
}

const CONDITION_FRAME_PHRASES_CJK: &[&str] = &[
    "只有在",
    "只有当",
    "条件下",
    "情况下",
    "状态下",
    "使用者",
    "受术者",
    "持剑者",
    "仅当",
    "如果",
    "倘若",
    "假如",
    "一旦",
    "每当",
    "之时",
    "之际",
    "时候",
    "之后",
    "以后",
    "期间",
    "使用",
    "通过",
    "借助",
    "玩家",
    "角色",
    "立刻",
    "立即",
    "强制",
    "必然",
    "自动",
    "瞬间",
    "马上",
    "即可",
    "便可",
    "就可",
    "才会",
    "便会",
    "就会",
    "则会",
    "方能",
    "才能",
    "必须",
    "需要",
];

const CONDITION_SELF_ACTIVATION_CJK: &[&str] = &[
    "苏醒", "觉醒", "开启", "启动", "激活", "触发", "生效", "发动", "运转", "展开", "降临", "开始",
    "完成", "执行", "运行",
];

const CONDITION_SELF_ACTIVATION_EN: &[&str] = &[
    "awaken",
    "awakens",
    "awakened",
    "awakening",
    "activate",
    "activates",
    "activated",
    "activation",
    "trigger",
    "triggers",
    "triggered",
    "active",
    "enabled",
    "starts",
    "started",
    "begins",
    "begun",
];

const CONDITION_FRAME_WORDS_EN: &[&str] = &[
    "only",
    "when",
    "whenever",
    "if",
    "after",
    "upon",
    "once",
    "during",
    "under",
    "by",
    "the",
    "is",
    "are",
    "was",
    "were",
    "be",
    "been",
    "being",
    "to",
    "of",
    "in",
    "on",
    "at",
    "with",
    "a",
    "an",
    "and",
    "or",
    "for",
    "from",
    "into",
    "onto",
    "this",
    "that",
    "it",
    "its",
    "they",
    "their",
    "user",
    "player",
    "character",
    "using",
    "use",
    "will",
    "shall",
    "must",
    "can",
    "may",
    "then",
    "also",
    "just",
    "has",
    "have",
    "had",
    "does",
    "did",
];

const CONDITION_DIRECT_NEGATORS_CJK: &[&str] = &[
    "并不是",
    "并非",
    "绝非",
    "不是",
    "没有",
    "并未",
    "尚未",
    "还未",
    "从无",
    "非",
    "未",
    "没",
    "无",
    "不",
];

const CONDITION_DIRECT_NEGATORS_EN: &[&str] = &[
    "not a ", "not the ", "isn't ", "aren't ", "wasn't ", "weren't ", "without ", "never ", "not ",
    "no ",
];

const CONDITION_NON_ACTION_CUES_CJK: &[&str] = &[
    "没有触碰",
    "并未触碰",
    "未触碰",
    "不去碰",
    "不触碰",
    "没有碰",
    "没碰",
    "没有接触",
    "未接触",
    "只是远看",
    "远远地看",
    "远远看",
    "远观",
    "只是看了一眼",
    "只是看着",
    "并未动手",
    "没有动手",
    "没有使用",
    "未使用",
];

const CONDITION_NON_ACTION_CUES_EN: &[&str] = &[
    "did not touch",
    "didn't touch",
    "without touching",
    "not touching",
    "only looked",
    "only glanced",
    "just looked",
    "just glanced",
    "from a distance",
];

fn is_condition_cjk_split_char(ch: char) -> bool {
    matches!(
        ch,
        '时' | '后'
            | '下'
            | '的'
            | '了'
            | '把'
            | '将'
            | '在'
            | '会'
            | '才'
            | '就'
            | '便'
            | '之'
            | '于'
            | '被'
            | '让'
            | '给'
            | '向'
            | '从'
            | '到'
            | '与'
            | '和'
            | '或'
            | '其'
            | '此'
            | '该'
            | '这'
            | '那'
            | '一'
            | '个'
            | '每'
            | '对'
            | '为'
            | '以'
            | '而'
            | '并'
            | '且'
            | '也'
            | '都'
            | '仍'
            | '还'
            | '已'
            | '正'
            | '很'
            | '太'
            | '最'
            | '当'
            | '若'
            | '如'
            | '但'
            | '却'
            | '只'
            | '仅'
            | '须'
            | '必'
            | '能'
            | '可'
    )
}

fn collect_source_identity_terms(
    edge: &CompiledDependencyEdge,
    state: &IndexedRetrievalState,
) -> Vec<String> {
    let source_key = (edge.source_book.clone(), edge.source_uid);
    let mut terms = Vec::<String>::new();
    let mut seen = HashSet::<String>::new();
    let mut push_term = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.chars().count() < 2 {
            return;
        }
        let lower = trimmed.to_lowercase();
        if seen.insert(lower.clone()) {
            terms.push(lower);
        }
        let norm = normalize_entity_token(trimmed);
        if norm.chars().count() >= 2 && seen.insert(norm.clone()) {
            terms.push(norm);
        }
    };

    if let Some(header) = state.header_by_key.get(&source_key) {
        let stripped = strip_acu_meta_comment(&header.comment);
        push_term(&stripped);
        for key in &header.keys {
            for part in split_compound_world_key(key) {
                push_term(part);
            }
        }
    }
    if !edge.source_unit_id.is_empty()
        && let Some(cand) = state.candidates_by_id.get(&edge.source_unit_id)
    {
        push_term(&cand.unit.title);
    }
    for alias in &state.compiled_aliases {
        if alias.book_name == edge.source_book && alias.uid == edge.source_uid {
            push_term(&alias.alias_raw);
            push_term(&alias.canonical_name);
        }
    }

    // Longest-first so stripping `"滴血银匕"` happens before `"银匕"`.
    terms.sort_by(|a, b| {
        b.chars()
            .count()
            .cmp(&a.chars().count())
            .then_with(|| a.cmp(b))
    });
    terms
}

fn strip_cjk_phrases(input: &str, phrases: &[&str]) -> String {
    let mut out = input.to_string();
    for phrase in phrases {
        if !phrase.is_empty() && out.contains(phrase) {
            out = out.replace(phrase, " ");
        }
    }
    out
}

fn extract_condition_tokens(
    raw_text: &str,
    source_terms: &[String],
    strip_self_activation: bool,
) -> Vec<(String, bool)> {
    let mut cleaned = strip_cjk_phrases(&raw_text.to_lowercase(), CONDITION_FRAME_PHRASES_CJK);
    if strip_self_activation {
        cleaned = strip_cjk_phrases(&cleaned, CONDITION_SELF_ACTIVATION_CJK);
    }
    for src in source_terms {
        if src.chars().count() >= 2 && cleaned.contains(src.as_str()) {
            cleaned = cleaned.replace(src.as_str(), " ");
        }
    }

    let mut tokens = Vec::<(String, bool)>::new();
    let mut seen = HashSet::<String>::new();
    let mut cjk_buf = String::new();
    let mut ascii_buf = String::new();

    let flush_cjk =
        |buf: &mut String, out: &mut Vec<(String, bool)>, seen: &mut HashSet<String>| {
            if buf.chars().count() >= 2
                && !CJK_STOP_NGRAMS.contains(&buf.as_str())
                && seen.insert(buf.clone())
            {
                out.push((buf.clone(), true));
            }
            buf.clear();
        };

    let flush_ascii = |buf: &mut String,
                       out: &mut Vec<(String, bool)>,
                       seen: &mut HashSet<String>,
                       strip_self_activation: bool,
                       source_terms: &[String]| {
        if buf.len() >= 3
            && !buf.chars().all(|c| c.is_ascii_digit())
            && !CONDITION_FRAME_WORDS_EN.contains(&buf.as_str())
            && (!strip_self_activation || !CONDITION_SELF_ACTIVATION_EN.contains(&buf.as_str()))
            && !source_terms.iter().any(|s| s == buf)
            && seen.insert(buf.clone())
        {
            out.push((buf.clone(), false));
        }
        buf.clear();
    };

    for ch in cleaned.chars() {
        if is_cjk_char(ch) {
            flush_ascii(
                &mut ascii_buf,
                &mut tokens,
                &mut seen,
                strip_self_activation,
                source_terms,
            );
            if is_condition_cjk_split_char(ch) {
                flush_cjk(&mut cjk_buf, &mut tokens, &mut seen);
            } else {
                cjk_buf.push(ch);
            }
        } else if ch.is_ascii_alphanumeric() {
            flush_cjk(&mut cjk_buf, &mut tokens, &mut seen);
            ascii_buf.push(ch.to_ascii_lowercase());
        } else {
            flush_cjk(&mut cjk_buf, &mut tokens, &mut seen);
            flush_ascii(
                &mut ascii_buf,
                &mut tokens,
                &mut seen,
                strip_self_activation,
                source_terms,
            );
        }
    }
    flush_cjk(&mut cjk_buf, &mut tokens, &mut seen);
    flush_ascii(
        &mut ascii_buf,
        &mut tokens,
        &mut seen,
        strip_self_activation,
        source_terms,
    );

    tokens
}

fn cjk_token_bigrams(token: &str) -> Vec<String> {
    let chars: Vec<char> = token.chars().collect();
    if chars.len() < 2 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(chars.len().saturating_sub(1));
    for w in chars.windows(2) {
        let gram: String = w.iter().collect();
        if !CJK_STOP_NGRAMS.contains(&gram.as_str()) {
            out.push(gram);
        }
    }
    out
}

fn is_cjk_match_preceded_by_negator(text_lower: &str, match_pos: usize) -> bool {
    let prefix = text_lower[..match_pos].trim_end();
    CONDITION_DIRECT_NEGATORS_CJK
        .iter()
        .any(|&neg| prefix.ends_with(neg))
}

fn is_en_match_preceded_by_negator(text_lower: &str, match_pos: usize) -> bool {
    let prefix = &text_lower[..match_pos];
    CONDITION_DIRECT_NEGATORS_EN.iter().any(|&neg| {
        if let Some(before) = prefix.strip_suffix(neg) {
            before
                .as_bytes()
                .last()
                .is_none_or(|b| !(b.is_ascii_alphanumeric() || *b == b'_'))
        } else {
            false
        }
    })
}

fn is_token_directly_negated_in(text_lower: &str, token: &str, is_cjk: bool) -> bool {
    if text_lower.is_empty() || token.is_empty() {
        return false;
    }
    if is_cjk {
        let mut needles = vec![token.to_string()];
        let chars: Vec<char> = token.chars().collect();
        if chars.len() >= 4 {
            let head: String = chars[..2].iter().collect();
            let tail: String = chars[chars.len() - 2..].iter().collect();
            if !CJK_STOP_NGRAMS.contains(&head.as_str()) {
                needles.push(head);
            }
            if tail != needles[needles.len() - 1] && !CJK_STOP_NGRAMS.contains(&tail.as_str()) {
                needles.push(tail);
            }
        }
        for needle in needles {
            let mut offset = 0usize;
            while let Some(rel) = text_lower[offset..].find(&needle) {
                let pos = offset + rel;
                if is_cjk_match_preceded_by_negator(text_lower, pos) {
                    return true;
                }
                offset = pos + needle.len();
            }
        }
        false
    } else {
        let mut offset = 0usize;
        while let Some(rel) = text_lower[offset..].find(token) {
            let pos = offset + rel;
            if matches_cue_at(text_lower, pos, token)
                && is_en_match_preceded_by_negator(text_lower, pos)
            {
                return true;
            }
            offset = pos + token.len();
        }
        false
    }
}

fn is_token_positively_present_in(text_lower: &str, token: &str, is_cjk: bool) -> bool {
    if text_lower.is_empty() || token.is_empty() {
        return false;
    }
    if is_cjk {
        let mut needles = vec![token.to_string()];
        if token.chars().count() >= 3 {
            for gram in cjk_token_bigrams(token) {
                if !needles.contains(&gram) {
                    needles.push(gram);
                }
            }
        }
        for needle in needles {
            let mut offset = 0usize;
            while let Some(rel) = text_lower[offset..].find(&needle) {
                let pos = offset + rel;
                if !is_cjk_match_preceded_by_negator(text_lower, pos) {
                    return true;
                }
                offset = pos + needle.len();
            }
        }
        false
    } else {
        let mut offset = 0usize;
        while let Some(rel) = text_lower[offset..].find(token) {
            let pos = offset + rel;
            if matches_cue_at(text_lower, pos, token)
                && !is_en_match_preceded_by_negator(text_lower, pos)
            {
                return true;
            }
            offset = pos + token.len();
        }
        false
    }
}

fn has_explicit_non_action_cue(text_lower: &str) -> bool {
    if CONDITION_NON_ACTION_CUES_CJK
        .iter()
        .any(|&cue| text_lower.contains(cue))
    {
        return true;
    }
    for &cue in CONDITION_NON_ACTION_CUES_EN {
        let mut offset = 0usize;
        while let Some(rel) = text_lower[offset..].find(cue) {
            let pos = offset + rel;
            if matches_cue_at(text_lower, pos, cue) {
                return true;
            }
            offset = pos + cue.len();
        }
    }
    false
}

fn strip_inline_tag_glosses(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        let close_opt = match chars[i] {
            '（' => Some('）'),
            '(' => Some(')'),
            '「' => Some('」'),
            '『' => Some('』'),
            _ => None,
        };
        if let Some(close) = close_opt
            && let Some(rel_end) = chars[i + 1..].iter().position(|&c| c == close)
        {
            let inner = &chars[i + 1..i + 1 + rel_end];
            // Strip pure ASCII/identifier/tag glosses (e.g. `（GLANCE_BLOODLINE_03）`, `「V12_MARKER」`)
            // while preserving any CJK prose inside parentheses (e.g. `（仅限满月时）`).
            let is_ascii_tag_gloss = !inner.is_empty()
                && inner.iter().all(|&c| {
                    c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | ':' | '.' | ' ')
                });
            if is_ascii_tag_gloss {
                i += rel_end + 2;
                continue;
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out
}

fn mask_source_identity_mentions(text_lower: &str, source_terms: &[String]) -> String {
    if text_lower.is_empty() || source_terms.is_empty() {
        return text_lower.to_string();
    }
    let mut masked = text_lower.to_string();
    for src in source_terms {
        if src.chars().count() >= 2 && masked.contains(src.as_str()) {
            masked = masked.replace(src.as_str(), " ");
        }
    }
    masked
}

/// Pure-local offline fallback evaluator for `is_conditional_positive()` edges.
///
/// MUST ONLY be called when `has_runtime_agent == false` (no LLM available). On the Agent-First
/// path (`has_runtime_agent == true`), ALL conditional positive edges bypass this function and
/// route directly to the Agent for semantic adjudication.
fn evaluate_condition_locally_fallback(
    edge: &CompiledDependencyEdge,
    state: &IndexedRetrievalState,
    query_signals: &QuerySignals,
    req: &PlannedWorldContextRequest,
) -> ConditionalEdgeStatus {
    let condition = edge.activation_condition.trim();
    if condition.is_empty() {
        return ConditionalEdgeStatus::Unknown;
    }

    let source_key = (edge.source_book.clone(), edge.source_uid);
    let source_terms = collect_source_identity_terms(edge, state);

    // 2. Self-referential already-activated hop check: when the source entry itself was just
    //    activated via upstream `DependencyClosure` (not a hop-0 seed), and the condition only
    //    states self-activation of that source entry (e.g. `"血脉苏醒后"` on `赤月血脉`),
    //    treat it as Satisfied without requiring redundant user repetition.
    if state.closure_added_entries.contains(&source_key) {
        let stripped_cond = strip_inline_tag_glosses(condition);
        let cond_lower = stripped_cond.to_lowercase();
        let has_self_act_verb = CONDITION_SELF_ACTIVATION_CJK
            .iter()
            .any(|&v| cond_lower.contains(v))
            || CONDITION_SELF_ACTIVATION_EN.iter().any(|&v| {
                cond_lower
                    .find(v)
                    .is_some_and(|pos| matches_cue_at(&cond_lower, pos, v))
            });
        let remaining_after_self = extract_condition_tokens(&stripped_cond, &source_terms, true);
        let all_covered_by_source = remaining_after_self.iter().all(|(tok, _)| {
            let tok_norm = normalize_entity_token(tok);
            !tok_norm.is_empty()
                && source_terms
                    .iter()
                    .any(|src| src.contains(&tok_norm) || tok_norm.contains(src.as_str()))
        });
        if all_covered_by_source && (has_self_act_verb || !remaining_after_self.is_empty()) {
            return ConditionalEdgeStatus::Satisfied;
        }
    }

    // 1. Extract meaningful non-source condition tokens.
    let condition_tokens = extract_condition_tokens(condition, &source_terms, false);
    if condition_tokens.is_empty() {
        return ConditionalEdgeStatus::Unknown;
    }

    // 3. Explicit negation check (`Unsatisfied`) on current user input & latest turn.
    //    Mask out the triggering item/entry's own name (`source_terms`, e.g. `"满月银匕"` or
    //    `"滴血银匕"`) so mentioning the item's name never falsely satisfies or overrides a
    //    negated environmental/action condition (`"不是满月"`, `"没有触碰"`).
    let current_user_lower = req.user_input.trim().to_lowercase();
    let current_user_masked = mask_source_identity_mentions(&current_user_lower, &source_terms);
    let latest_turn_masked = if query_signals.turn_mode != TurnContinuityMode::TopicPivot {
        req.chat_history
            .last()
            .map(|(_, c)| mask_source_identity_mentions(&c.trim().to_lowercase(), &source_terms))
            .unwrap_or_default()
    } else {
        String::new()
    };

    for (tok, is_cjk) in &condition_tokens {
        let negated_in_user = is_token_directly_negated_in(&current_user_masked, tok, *is_cjk);
        let positive_in_user = is_token_positively_present_in(&current_user_masked, tok, *is_cjk);
        if negated_in_user && !positive_in_user {
            return ConditionalEdgeStatus::Unsatisfied;
        }
        if !latest_turn_masked.is_empty()
            && is_token_directly_negated_in(&latest_turn_masked, tok, *is_cjk)
            && !positive_in_user
        {
            return ConditionalEdgeStatus::Unsatisfied;
        }
    }

    // 4. Positive lexical grounding check across current user input + up to 2 recent turns
    //    (with `source_terms` masked out so item names never self-trigger action conditions).
    let mut grounding_parts = Vec::<String>::with_capacity(3);
    if !current_user_masked.is_empty() {
        grounding_parts.push(current_user_masked);
    }
    if query_signals.turn_mode != TurnContinuityMode::TopicPivot {
        for (_, content) in req.chat_history.iter().rev().take(2) {
            let trimmed = content.trim();
            if !trimmed.is_empty() {
                grounding_parts.push(mask_source_identity_mentions(
                    &trimmed.to_lowercase(),
                    &source_terms,
                ));
            }
        }
    }
    let grounding_lower = grounding_parts.join("\n");

    let matched = condition_tokens
        .iter()
        .filter(|(tok, is_cjk)| is_token_positively_present_in(&grounding_lower, tok, *is_cjk))
        .count();
    let total = condition_tokens.len();
    let grounded = match total {
        0 => false,
        1 => matched >= 1,
        2 => matched >= 2,
        _ => matched.saturating_mul(2) >= total && matched >= 2,
    };

    if grounded && !has_explicit_non_action_cue(&current_user_lower) {
        ConditionalEdgeStatus::Satisfied
    } else if has_explicit_non_action_cue(&current_user_lower) {
        ConditionalEdgeStatus::Unsatisfied
    } else {
        ConditionalEdgeStatus::Unknown
    }
}

struct ClosureAdmissionContext<'a> {
    visited_units: &'a mut HashSet<UnitKey>,
    visited_entries: &'a mut HashSet<EntryKey>,
    blocked_entries: &'a mut HashSet<EntryKey>,
    claimed_groups: &'a mut HashMap<String, EntryKey>,
    slate_entry_keys: &'a mut HashSet<EntryKey>,
    slate_unit_ids: &'a mut HashSet<String>,
    current_slate_tokens: &'a mut usize,
    seen_uncertain: &'a mut HashSet<UncertainDedupKey>,
    next_frontier_units: &'a mut Vec<UnitKey>,
    admitted_unit_ids: Option<&'a mut Vec<String>>,
    new_uncertain_hints_out: Option<&'a mut Vec<UncertainDependencyHint>>,
    undo_log: Option<&'a mut ConditionalExpansionUndoLog>,
}

fn record_uncertain_hint(
    edge: CompiledDependencyEdge,
    reason: &'static str,
    seen_uncertain: &mut HashSet<UncertainDedupKey>,
    state: &mut IndexedRetrievalState,
    new_hints_out: &mut Option<&mut Vec<UncertainDependencyHint>>,
    undo_log: Option<&mut ConditionalExpansionUndoLog>,
) {
    let before_len = state.uncertain_dependency_hints.len();
    push_uncertain_hint_unique(
        edge,
        reason,
        seen_uncertain,
        &mut state.uncertain_dependency_hints,
    );
    if state.uncertain_dependency_hints.len() > before_len {
        if let Some(undo) = undo_log {
            undo.ops.push(ConditionalExpansionUndoOp::PopUncertainHint);
        }
        if let Some(out) = new_hints_out.as_mut()
            && let Some(added) = state.uncertain_dependency_hints.last()
        {
            out.push(added.clone());
        }
    }
}

async fn hydrate_missing_closure_entries(
    service: &WorldCompilerService,
    edges: &[CompiledDependencyEdge],
    state: &mut IndexedRetrievalState,
) -> Result<(), ApplicationError> {
    let mut missing_entry_keys = Vec::<EntryKey>::new();
    let mut seen_missing = HashSet::<EntryKey>::new();
    for edge in edges {
        let target_key = (edge.target_book.clone(), edge.target_uid);
        if !state.fg_entries.contains_key(&target_key) && seen_missing.insert(target_key.clone()) {
            missing_entry_keys.push(target_key);
        }
    }
    if missing_entry_keys.is_empty() {
        return Ok(());
    }
    let fetched = service
        .world_compiler_repository()
        .list_compiled_entries_for_keys(&missing_entry_keys)
        .await?;
    for rec in fetched {
        let key = (rec.book_name.clone(), rec.uid);
        let Some(header) = state.header_by_key.get(&key) else {
            continue;
        };
        if is_valid_closure_entry_record(&rec, header, &state.mandatory_active_entries) {
            state.fg_entries.insert(key, rec);
        }
    }
    Ok(())
}

async fn hydrate_closure_target_units(
    service: &WorldCompilerService,
    edges: &[CompiledDependencyEdge],
    state: &mut IndexedRetrievalState,
) -> Result<HashMap<EntryKey, Vec<CompiledUnit>>, ApplicationError> {
    let mut units_by_target = HashMap::<EntryKey, Vec<CompiledUnit>>::new();
    let mut missing_unit_keys = Vec::<EntryKey>::new();
    let mut seen_missing_units = HashSet::<EntryKey>::new();
    for edge in edges {
        let target_key = (edge.target_book.clone(), edge.target_uid);
        if units_by_target.contains_key(&target_key) {
            continue;
        }
        let Some(header) = state.header_by_key.get(&target_key) else {
            continue;
        };
        let Some(rec) = state.fg_entries.get(&target_key) else {
            continue;
        };
        if !is_valid_closure_entry_record(rec, header, &state.mandatory_active_entries) {
            continue;
        }
        let existing = collect_existing_entry_units(&target_key, state, header, rec);
        if existing.is_empty() {
            if seen_missing_units.insert(target_key.clone()) {
                missing_unit_keys.push(target_key);
            }
        } else {
            units_by_target.insert(target_key, existing);
        }
    }
    if !missing_unit_keys.is_empty() {
        let fetched_units = service
            .world_compiler_repository()
            .list_compiled_units_for_entries(&missing_unit_keys)
            .await?;
        let mut valid_fetched = Vec::<CompiledUnit>::new();
        for unit in fetched_units {
            let key = (unit.book_name.clone(), unit.uid);
            let Some(header) = state.header_by_key.get(&key) else {
                continue;
            };
            let Some(rec) = state.fg_entries.get(&key) else {
                continue;
            };
            if unit.content_sha256 != rec.content_sha256
                || (!header.content_sha256.is_empty()
                    && unit.content_sha256 != header.content_sha256)
            {
                continue;
            }
            valid_fetched.push(unit.clone());
            units_by_target.entry(key).or_default().push(unit);
        }
        if !valid_fetched.is_empty() {
            state
                .exclusivity_index
                .ingest_units(&valid_fetched, &state.header_by_key);
            if state.use_coarse_prefilter {
                for unit in valid_fetched {
                    let key = (unit.book_name.clone(), unit.uid);
                    let idx = state.raw_fg_units.len();
                    state.raw_fg_units.push(unit);
                    state.raw_units_by_entry.entry(key).or_default().push(idx);
                }
            }
        }
    }
    Ok(units_by_target)
}

#[allow(clippy::too_many_arguments)]
fn admit_closure_target_edge(
    edge: CompiledDependencyEdge,
    hop: usize,
    req: &PlannedWorldContextRequest,
    units_by_target: &HashMap<EntryKey, Vec<CompiledUnit>>,
    state: &mut IndexedRetrievalState,
    query_signals: &QuerySignals,
    budget: usize,
    ctx: &mut ClosureAdmissionContext<'_>,
    trace: &mut WorldCompilerTurnTrace,
) -> bool {
    let target_key = (edge.target_book.clone(), edge.target_uid);
    if is_edge_target_visited(
        &edge,
        ctx.visited_units,
        ctx.visited_entries,
        ctx.blocked_entries,
    ) {
        return false;
    }
    if state.closure_added_entries.len() >= MAX_CLOSURE_ENTRIES
        && !state.closure_added_entries.contains(&target_key)
    {
        if let Some(header) = state.header_by_key.get(&target_key)
            && let Some(rec) = state.fg_entries.get(&target_key)
            && is_valid_closure_entry_record(rec, header, &state.mandatory_active_entries)
            && units_by_target
                .get(&target_key)
                .is_some_and(|units| !units.is_empty())
        {
            if let Some(undo) = ctx.undo_log.as_deref_mut() {
                undo.record_closure_truncated(state);
            }
            state.closure_truncated = true;
            record_uncertain_hint(
                edge,
                "capacity_truncated",
                ctx.seen_uncertain,
                state,
                &mut ctx.new_uncertain_hints_out,
                ctx.undo_log.as_deref_mut(),
            );
        }
        return false;
    }

    let Some(header) = state.header_by_key.get(&target_key).cloned() else {
        ctx.blocked_entries.insert(target_key);
        return false;
    };
    let Some(rec) = state.fg_entries.get(&target_key).cloned() else {
        ctx.blocked_entries.insert(target_key);
        return false;
    };
    if !is_valid_closure_entry_record(&rec, &header, &state.mandatory_active_entries) {
        ctx.blocked_entries.insert(target_key);
        return false;
    }

    let Some(entry_units) = units_by_target.get(&target_key) else {
        ctx.blocked_entries.insert(target_key);
        return false;
    };
    if entry_units.is_empty() {
        ctx.blocked_entries.insert(target_key);
        return false;
    }

    // Dynamic EJS admission parity: never admit unevaluated dynamic EJS without a runtime pass.
    let entry_is_dynamic_ejs = rec.requires_runtime_eval
        || entry_units.iter().any(|u| {
            u.requires_runtime_eval || u.compact_text.contains(DYNAMIC_EJS_RUNTIME_MARKER)
        });
    let has_runtime_pass = req
        .pre_evaluated_entries
        .get(&target_key)
        .is_some_and(|s| !s.trim().is_empty() && !has_dynamic_ejs_logic(s));
    if entry_is_dynamic_ejs && !has_runtime_pass {
        trace.diagnostics.push(format!(
            "closure_blocked_dynamic_ejs: {}#{}",
            target_key.0, target_key.1
        ));
        ctx.blocked_entries.insert(target_key);
        return false;
    }

    // Mutual-exclusivity conflict check against currently loaded slate entries.
    let target_groups = collect_entry_exclusive_groups(&target_key, entry_units, state);
    if let Some(conflict_group) = target_groups.iter().find(|group| {
        ctx.claimed_groups.get(*group).is_some_and(|winner| {
            state
                .exclusivity_index
                .conflicts(group, winner, &target_key)
        })
    }) {
        trace.diagnostics.push(format!(
            "closure_exclusivity_conflict_deferred: {}#{} (group={conflict_group})",
            target_key.0, target_key.1
        ));
        record_uncertain_hint(
            edge,
            "exclusivity_conflict",
            ctx.seen_uncertain,
            state,
            &mut ctx.new_uncertain_hints_out,
            ctx.undo_log.as_deref_mut(),
        );
        ctx.blocked_entries.insert(target_key);
        return false;
    }

    // Target-unit precision: admit ONLY the exact referenced unit when `target_unit_id` is
    // non-empty; fail closed (never admit arbitrary fallback sibling units) if invalidated.
    let precise_unit_target = !edge.target_unit_id.is_empty();
    let selected_units: Vec<CompiledUnit> = if precise_unit_target {
        let target_unit_key = (
            target_key.0.clone(),
            target_key.1,
            edge.target_unit_id.clone(),
        );
        if ctx.visited_units.contains(&target_unit_key) {
            if ctx.slate_unit_ids.contains(&edge.target_unit_id) {
                record_resolved_mention(
                    &edge,
                    &target_key,
                    &mut state.resolved_closure_mentions,
                    ctx.undo_log.as_deref_mut(),
                );
            }
            return false;
        }
        if let Some(exact_unit) = entry_units
            .iter()
            .find(|u| u.unit_id == edge.target_unit_id)
        {
            vec![exact_unit.clone()]
        } else {
            trace.diagnostics.push(format!(
                "closure: stale_target_unit_missing={}#{}#{}",
                edge.target_book, edge.target_uid, edge.target_unit_id
            ));
            record_uncertain_hint(
                edge,
                "stale_target_unit_missing",
                ctx.seen_uncertain,
                state,
                &mut ctx.new_uncertain_hints_out,
                ctx.undo_log.as_deref_mut(),
            );
            ctx.visited_units.insert(target_unit_key);
            return false;
        }
    } else {
        let mut all = entry_units.clone();
        all.sort_by(|a, b| {
            (b.facet == "core")
                .cmp(&(a.facet == "core"))
                .then_with(|| a.byte_start.cmp(&b.byte_start))
                .then_with(|| a.unit_id.cmp(&b.unit_id))
        });
        all.truncate(MAX_CLOSURE_UNITS_PER_ENTRY);
        all
    };

    let hop_decay = (hop.saturating_sub(1) as f32) * 0.08;
    let closure_score = (2.15
        * edge
            .confidence
            .clamp(DEPENDENCY_CLOSURE_HIGH_CONFIDENCE, 1.0)
        - hop_decay)
        .max(1.45);

    let mut admissible_evals = Vec::<CandidateEval>::with_capacity(selected_units.len());
    for unit in selected_units {
        let mut eval = if let Some(existing) = state.candidates_by_id.get(&unit.unit_id) {
            existing.clone()
        } else {
            evaluate_router_lookup_unit_candidate(&unit, &rec, &header, state, query_signals)
        };
        apply_ambiguous_only_router_guard(&mut eval, &header, state);

        if eval.is_quarantined_ambiguous()
            || (eval.is_sensory_skill()
                && !state.focused_sensory_books.contains(&eval.unit.book_name))
        {
            continue;
        }

        eval.push_reason(CandidateReason::DependencyClosure);
        if is_candidate_admissible(&eval, &state.focused_sensory_books).is_err() {
            continue;
        }

        eval.score = eval.score.max(closure_score);
        eval.lexical_evidence = eval.lexical_evidence.max(1.35);
        eval.has_strong_specific_lexical_evidence = true;
        admissible_evals.push(eval);
    }

    if admissible_evals.is_empty() {
        if precise_unit_target {
            ctx.visited_units.insert((
                target_key.0.clone(),
                target_key.1,
                edge.target_unit_id.clone(),
            ));
        } else {
            ctx.visited_entries.insert(target_key);
        }
        return false;
    }

    // Remaining token headroom check against turn budget.
    let added_tokens: usize = admissible_evals
        .iter()
        .filter(|e| !ctx.slate_unit_ids.contains(&e.unit.unit_id))
        .fold(0usize, |acc, e| acc.saturating_add(e.unit.token_count));
    if ctx.current_slate_tokens.saturating_add(added_tokens) > budget {
        trace.diagnostics.push(format!(
            "closure_budget_deferred: {}#{} (+{}t, current={}t, budget={}t)",
            target_key.0, target_key.1, added_tokens, *ctx.current_slate_tokens, budget
        ));
        let deferred_target_unit_id = edge.target_unit_id.clone();
        record_uncertain_hint(
            edge,
            "budget_pressure",
            ctx.seen_uncertain,
            state,
            &mut ctx.new_uncertain_hints_out,
            ctx.undo_log.as_deref_mut(),
        );
        if precise_unit_target {
            ctx.visited_units
                .insert((target_key.0.clone(), target_key.1, deferred_target_unit_id));
        } else {
            ctx.visited_entries.insert(target_key);
        }
        return false;
    }

    for eval in admissible_evals {
        let unit_id = eval.unit.unit_id.clone();
        let entry_total_tokens = eval.entry_total_tokens;
        let prev_cand = state.candidates_by_id.insert(unit_id.clone(), eval.clone());
        if let Some(undo) = ctx.undo_log.as_deref_mut() {
            undo.ops
                .push(ConditionalExpansionUndoOp::RestoreCandidateById {
                    unit_id: unit_id.clone(),
                    prev: prev_cand,
                });
        }
        let needs_unit_id_insert = state
            .unit_ids_by_entry
            .get(&target_key)
            .is_none_or(|ids| !ids.contains(&unit_id));
        if needs_unit_id_insert {
            if let Some(undo) = ctx.undo_log.as_deref_mut() {
                undo.ops
                    .push(ConditionalExpansionUndoOp::RestoreUnitIdsByEntry {
                        key: target_key.clone(),
                        prev: state.unit_ids_by_entry.get(&target_key).cloned(),
                    });
            }
            let entry_unit_ids = state
                .unit_ids_by_entry
                .entry(target_key.clone())
                .or_default();
            entry_unit_ids.push(unit_id.clone());
            let cands = &state.candidates_by_id;
            entry_unit_ids.sort_by(|a, b| {
                let a_start = cands.get(a).map_or(usize::MAX, |c| c.unit.byte_start);
                let b_start = cands.get(b).map_or(usize::MAX, |c| c.unit.byte_start);
                a_start.cmp(&b_start).then_with(|| a.cmp(b))
            });
        }
        let prev_total_tokens = state.entry_total_tokens_by_key.get(&target_key).copied();
        if prev_total_tokens.is_none_or(|prev| entry_total_tokens > prev) {
            if let Some(undo) = ctx.undo_log.as_deref_mut() {
                undo.ops
                    .push(ConditionalExpansionUndoOp::RestoreEntryTotalTokens {
                        key: target_key.clone(),
                        prev: prev_total_tokens,
                    });
            }
            state
                .entry_total_tokens_by_key
                .insert(target_key.clone(), entry_total_tokens);
        }

        if ctx.slate_unit_ids.insert(unit_id.clone()) {
            *ctx.current_slate_tokens = ctx
                .current_slate_tokens
                .saturating_add(eval.unit.token_count);
            if let Some(undo) = ctx.undo_log.as_deref_mut() {
                undo.ops.push(ConditionalExpansionUndoOp::PopSlate);
            }
            state.candidate_slate.push(eval);
        } else if let Some((idx, slot)) = state
            .candidate_slate
            .iter_mut()
            .enumerate()
            .find(|(_, c)| c.unit.unit_id == unit_id)
        {
            let prev_slot = std::mem::replace(slot, eval);
            if let Some(undo) = ctx.undo_log.as_deref_mut() {
                undo.ops.push(ConditionalExpansionUndoOp::RestoreSlateSlot {
                    idx,
                    prev: prev_slot,
                });
            }
        }
        if let Some(admitted_out) = ctx.admitted_unit_ids.as_mut()
            && !admitted_out.contains(&unit_id)
        {
            admitted_out.push(unit_id.clone());
        }

        let admitted_unit_key = (target_key.0.clone(), target_key.1, unit_id);
        if ctx.visited_units.insert(admitted_unit_key.clone()) {
            ctx.next_frontier_units.push(admitted_unit_key);
        }
    }

    if precise_unit_target {
        ctx.visited_units.insert((
            target_key.0.clone(),
            target_key.1,
            edge.target_unit_id.clone(),
        ));
    }
    ctx.visited_entries.insert(target_key.clone());

    for group in target_groups {
        ctx.claimed_groups
            .entry(group)
            .or_insert_with(|| target_key.clone());
    }
    record_resolved_mention(
        &edge,
        &target_key,
        &mut state.resolved_closure_mentions,
        ctx.undo_log.as_deref_mut(),
    );
    ctx.slate_entry_keys.insert(target_key.clone());
    if state.closure_added_entries.insert(target_key.clone())
        && let Some(undo) = ctx.undo_log.as_deref_mut()
    {
        undo.ops
            .push(ConditionalExpansionUndoOp::RemoveClosureAddedEntry(
                target_key,
            ));
    }
    true
}

fn withdraw_unverified_non_direct_candidates(
    state: &mut IndexedRetrievalState,
    trace: &mut WorldCompilerTurnTrace,
) {
    let before_len = state.candidate_slate.len();
    state
        .candidate_slate
        .retain(|cand| cand.has_reason(CandidateReason::ExactKey) || cand.source_mandatory_active);
    let withdrew = before_len.saturating_sub(state.candidate_slate.len());
    if withdrew > 0 {
        trace.diagnostics.push(format!(
            "closure: authority_guard_withdrew_unverified={withdrew}"
        ));
    }
}

/// Expands `state.candidate_slate` via bounded, cycle-safe, unit-to-unit & polarity-aware BFS
/// over persisted `world_ir_dependencies` edges in the active mounted scope.
///
/// Conditional positive edges (`is_conditional_positive()`) are NEVER silently expanded when
/// `has_runtime_agent == true`; they route straight into `uncertain_dependency_hints` with
/// reason `"conditional_activation"` so the Agent adjudicates them semantically. Only when
/// `has_runtime_agent == false` (pure local offline fallback) does the conservative lexical
/// fallback evaluate them.
#[allow(clippy::too_many_arguments)]
pub(super) async fn expand_local_dependency_closure(
    service: &WorldCompilerService,
    req: &PlannedWorldContextRequest,
    state: &mut IndexedRetrievalState,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    query_signals: &QuerySignals,
    budget: usize,
    has_runtime_agent: bool,
    trace: &mut WorldCompilerTurnTrace,
) -> Result<(), ApplicationError> {
    if state.candidate_slate.is_empty() || budget == 0 {
        return Ok(());
    }

    let live_scope_books: Vec<String> = state
        .header_by_key
        .keys()
        .filter(|(book, _)| book_scope_by_name.contains_key(book))
        .map(|(book, _)| book.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let active_scope_hash = compute_scope_hash(&live_scope_books);

    let sensory_manifest_books: HashSet<String> = state
        .manifests
        .iter()
        .filter(|m| m.book_role == "sensory_craft_pack")
        .map(|m| m.book_name.clone())
        .collect();

    let mut frontier_units = Vec::<UnitKey>::new();
    let mut visited_units = HashSet::<UnitKey>::new();
    let mut visited_entries = HashSet::<EntryKey>::new();
    let mut blocked_entries = HashSet::<EntryKey>::new();
    let mut claimed_groups = HashMap::<String, EntryKey>::new();
    let mut slate_entry_keys = HashSet::<EntryKey>::new();

    // Conditional & Suppression Authority Guard:
    // An explicit compiled conditional (`is_conditional_positive()`) or suppressed
    // (`is_suppressed_in_closure()`) dependency edge from a directly user-grounded source
    // (`EXACT_KEY` or `source_mandatory_active`) MUST take precedence over non-exact semantic/PPR
    // smuggling (e.g. a dense embedding model retrieving `月蚀仪式` purely by cosine proximity to
    // `"新月/满月/满月银匕首"` even though the user never mentioned `月蚀仪式` and the dagger
    // explicitly gates it behind `"只有在满月之夜"`).
    // Withdraw any such non-directly-grounded target from `state.candidate_slate` BEFORE building
    // Hop 0 `frontier_units` / `visited_entries` so the Runtime Condition Evaluator / Agent (or
    // local fallback) properly adjudicates the edge, while NEVER withdrawing targets the user
    // explicitly grounded via `ExactKey` or `source_mandatory_active`.
    let has_non_direct_slate_candidate = state
        .candidate_slate
        .iter()
        .any(|cand| !cand.has_reason(CandidateReason::ExactKey) && !cand.source_mandatory_active);
    let direct_seed_units: Vec<UnitKey> = if has_non_direct_slate_candidate {
        state
            .candidate_slate
            .iter()
            .filter(|cand| {
                (cand.has_reason(CandidateReason::ExactKey) || cand.source_mandatory_active)
                    && is_grounded_closure_seed(
                        cand,
                        state,
                        book_scope_by_name,
                        &sensory_manifest_books,
                    )
            })
            .map(|cand| {
                (
                    cand.unit.book_name.clone(),
                    cand.unit.uid,
                    cand.unit.unit_id.clone(),
                )
            })
            .collect()
    } else {
        Vec::new()
    };
    if !direct_seed_units.is_empty() {
        let indirect_units: Vec<UnitKey> = state
            .candidate_slate
            .iter()
            .filter(|c| !c.has_reason(CandidateReason::ExactKey) && !c.source_mandatory_active)
            .map(|c| (c.unit.book_name.clone(), c.unit.uid, c.unit.unit_id.clone()))
            .collect();
        match service
            .world_compiler_repository()
            .list_candidate_dependencies_in_scope(
                &direct_seed_units,
                &indirect_units,
                &active_scope_hash,
                CLOSURE_HOP_MAX_SCAN_LIMIT + 1,
            )
            .await
            .map_err(ApplicationError::from)
        {
            Ok(edges) => {
                let saturated = edges.len() > CLOSURE_HOP_MAX_SCAN_LIMIT;
                let mut gated_target_entries = HashSet::<EntryKey>::new();
                let mut gated_target_units = HashSet::<String>::new();
                for edge in filter_and_sort_dependency_edges(edges, &direct_seed_units) {
                    if !book_scope_by_name.contains_key(&edge.target_book) || is_self_loop(&edge) {
                        continue;
                    }
                    if edge.is_suppressed_in_closure() || edge.is_conditional_positive() {
                        if edge.target_unit_id.is_empty() {
                            gated_target_entries.insert((edge.target_book, edge.target_uid));
                        } else {
                            gated_target_units.insert(edge.target_unit_id);
                        }
                    }
                }
                if !gated_target_entries.is_empty() || !gated_target_units.is_empty() {
                    state.candidate_slate.retain(|cand| {
                        let is_direct = cand.has_reason(CandidateReason::ExactKey)
                            || cand.source_mandatory_active;
                        if is_direct {
                            return true;
                        }
                        let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
                        let gated = gated_target_units.contains(&cand.unit.unit_id)
                            || gated_target_entries.contains(&entry_key);
                        if gated {
                            trace.diagnostics.push(format!(
                                "closure: gated_smuggled_target={}#{} ({})",
                                cand.unit.book_name,
                                cand.unit.uid,
                                sanitize_text_for_log(&cand.unit.unit_id),
                            ));
                        }
                        !gated
                    });
                }
                if saturated {
                    // Unseen conditional/suppressed edges may exist beyond the scan cap; fail
                    // closed by withdrawing remaining unverified non-direct candidates while
                    // preserving every `ExactKey` and `source_mandatory_active` candidate.
                    state.closure_truncated = true;
                    trace.diagnostics.push(format!(
                        "closure: authority_guard_scan_saturated (limit={CLOSURE_HOP_MAX_SCAN_LIMIT})"
                    ));
                    withdraw_unverified_non_direct_candidates(state, trace);
                }
            }
            Err(err) => {
                let safe_err = sanitize_error_for_log(&err);
                state.closure_truncated = true;
                trace
                    .diagnostics
                    .push(format!("closure: authority_guard_query_failed: {safe_err}"));
                withdraw_unverified_non_direct_candidates(state, trace);
            }
        }
    }

    for cand in &state.candidate_slate {
        let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
        let unit_key = (
            cand.unit.book_name.clone(),
            cand.unit.uid,
            cand.unit.unit_id.clone(),
        );
        slate_entry_keys.insert(entry_key.clone());

        if is_grounded_closure_seed(cand, state, book_scope_by_name, &sensory_manifest_books) {
            visited_entries.insert(entry_key.clone());
            if visited_units.insert(unit_key.clone()) {
                frontier_units.push(unit_key);
            }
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
    }

    let mut current_slate_tokens: usize = state
        .candidate_slate
        .iter()
        .fold(0usize, |acc, c| acc.saturating_add(c.unit.token_count));
    let mut slate_unit_ids: HashSet<String> = state
        .candidate_slate
        .iter()
        .map(|c| c.unit.unit_id.clone())
        .collect();
    let mut seen_uncertain = HashSet::<UncertainDedupKey>::new();
    let mut seen_suppressed = HashSet::<SuppressedDedupKey>::new();
    let mut suppressed_diag_count = 0usize;
    let mut max_hop_reached = 0usize;
    let mut frontier_unprobed = false;

    for hop in 1..=MAX_CLOSURE_DEPTH {
        if frontier_units.is_empty() || state.closure_added_entries.len() >= MAX_CLOSURE_ENTRIES {
            break;
        }
        frontier_unprobed = false;

        let frontier_entries = unique_frontier_entries(&frontier_units);
        let mut next_frontier_units = Vec::<UnitKey>::new();
        let mut hop_added_any = false;
        let mut seen_hop_auto_targets = HashSet::<TargetDedupKey>::new();
        let mut seen_hop_conditional_edges = HashSet::<UncertainDedupKey>::new();
        let mut current_limit = CLOSURE_HOP_INITIAL_LIMIT;
        let mut hop_errored = false;

        loop {
            let batch = match fetch_dependencies_with_saturation(
                service,
                &frontier_entries,
                &frontier_units,
                &active_scope_hash,
                current_limit,
            )
            .await
            {
                Ok(batch) => batch,
                Err(err) => {
                    let safe_err = sanitize_error_for_log(&err);
                    state.closure_truncated = true;
                    trace.diagnostics.push(format!(
                        "planner closure_list_dependencies_error: {safe_err}"
                    ));
                    hop_errored = true;
                    break;
                }
            };

            if batch.edges.is_empty() {
                break;
            }

            let sorted_edges = filter_and_sort_dependency_edges(batch.edges, &frontier_units);
            let mut high_conf_edges = Vec::<CompiledDependencyEdge>::new();
            let mut uncertain_edges = Vec::<CompiledDependencyEdge>::new();
            let mut local_conditional_edges = Vec::<CompiledDependencyEdge>::new();

            for edge in sorted_edges {
                if !book_scope_by_name.contains_key(&edge.target_book) || is_self_loop(&edge) {
                    continue;
                }

                if edge.is_suppressed_in_closure() {
                    record_suppressed_edge(
                        &edge,
                        &mut seen_suppressed,
                        &mut suppressed_diag_count,
                        state,
                        None,
                        trace,
                    );
                    continue;
                }

                let target_key = (edge.target_book.clone(), edge.target_uid);
                if is_edge_target_visited(&edge, &visited_units, &visited_entries, &blocked_entries)
                {
                    let target_already_in_slate = if edge.target_unit_id.is_empty() {
                        slate_entry_keys.contains(&target_key)
                    } else {
                        slate_unit_ids.contains(&edge.target_unit_id)
                    };
                    if edge.is_auto_expandable_in_closure() && target_already_in_slate {
                        record_resolved_mention(
                            &edge,
                            &target_key,
                            &mut state.resolved_closure_mentions,
                            None,
                        );
                    }
                    continue;
                }

                if !is_eligible_unvisited_target(
                    &target_key,
                    state,
                    book_scope_by_name,
                    &sensory_manifest_books,
                ) {
                    continue;
                }

                let target_dedup_key = (
                    edge.target_book.clone(),
                    edge.target_uid,
                    edge.target_unit_id.clone(),
                );

                if edge.is_auto_expandable_in_closure() {
                    if !seen_hop_auto_targets.insert(target_dedup_key) {
                        continue;
                    }
                    high_conf_edges.push(edge);
                } else if edge.is_conditional_positive() || edge.is_uncertain_for_agent() {
                    if seen_hop_auto_targets.contains(&target_dedup_key) {
                        continue;
                    }
                    let edge_dedup_key: UncertainDedupKey = (
                        edge.source_book.clone(),
                        edge.source_uid,
                        edge.source_unit_id.clone(),
                        edge.target_book.clone(),
                        edge.target_uid,
                        edge.target_unit_id.clone(),
                    );
                    if !seen_hop_conditional_edges.insert(edge_dedup_key) {
                        continue;
                    }
                    if edge.is_conditional_positive() {
                        if has_runtime_agent {
                            uncertain_edges.push(edge);
                        } else {
                            local_conditional_edges.push(edge);
                        }
                    } else {
                        uncertain_edges.push(edge);
                    }
                }
            }

            if state.use_coarse_prefilter && !uncertain_edges.is_empty() {
                hydrate_missing_closure_entries(service, &uncertain_edges, state).await?;
            }

            for edge in uncertain_edges {
                let target_key = (edge.target_book.clone(), edge.target_uid);
                let Some(header) = state.header_by_key.get(&target_key) else {
                    continue;
                };
                let Some(rec) = state.fg_entries.get(&target_key) else {
                    continue;
                };
                if !is_valid_closure_entry_record(rec, header, &state.mandatory_active_entries) {
                    continue;
                }
                let reason = uncertain_edge_reason(&edge);
                push_uncertain_hint_unique(
                    edge,
                    reason,
                    &mut seen_uncertain,
                    &mut state.uncertain_dependency_hints,
                );
            }

            // Pure local offline fallback (ONLY reachable when `has_runtime_agent == false`).
            if !has_runtime_agent && !local_conditional_edges.is_empty() {
                if state.use_coarse_prefilter {
                    hydrate_missing_closure_entries(service, &local_conditional_edges, state)
                        .await?;
                }
                for edge in local_conditional_edges {
                    let target_key = (edge.target_book.clone(), edge.target_uid);
                    let Some(header) = state.header_by_key.get(&target_key) else {
                        continue;
                    };
                    let Some(rec) = state.fg_entries.get(&target_key) else {
                        continue;
                    };
                    if !is_valid_closure_entry_record(rec, header, &state.mandatory_active_entries)
                    {
                        continue;
                    }
                    let status =
                        evaluate_condition_locally_fallback(&edge, state, query_signals, req);
                    trace.conditional_edges_evaluated =
                        trace.conditional_edges_evaluated.saturating_add(1);
                    match status {
                        ConditionalEdgeStatus::Satisfied => {
                            trace.conditional_edges_satisfied =
                                trace.conditional_edges_satisfied.saturating_add(1);
                            trace.diagnostics.push(format!(
                                "closure: conditional_edge_local_fallback={}#{}->{}#{} status=satisfied condition=\"{}\"",
                                edge.source_book,
                                edge.source_uid,
                                edge.target_book,
                                edge.target_uid,
                                sanitize_text_for_log(&edge.activation_condition),
                            ));
                            let target_dedup_key = (
                                edge.target_book.clone(),
                                edge.target_uid,
                                edge.target_unit_id.clone(),
                            );
                            if seen_hop_auto_targets.insert(target_dedup_key) {
                                high_conf_edges.push(edge);
                            }
                        }
                        ConditionalEdgeStatus::Unsatisfied => {
                            trace.conditional_edges_unsatisfied =
                                trace.conditional_edges_unsatisfied.saturating_add(1);
                            trace.diagnostics.push(format!(
                                "closure: conditional_edge_local_fallback={}#{}->{}#{} status=unsatisfied condition=\"{}\"",
                                edge.source_book,
                                edge.source_uid,
                                edge.target_book,
                                edge.target_uid,
                                sanitize_text_for_log(&edge.activation_condition),
                            ));
                        }
                        ConditionalEdgeStatus::Unknown => {
                            trace.conditional_edges_unknown =
                                trace.conditional_edges_unknown.saturating_add(1);
                            trace.diagnostics.push(format!(
                                "closure: conditional_edge_local_fallback={}#{}->{}#{} status=unknown condition=\"{}\"",
                                edge.source_book,
                                edge.source_uid,
                                edge.target_book,
                                edge.target_uid,
                                sanitize_text_for_log(&edge.activation_condition),
                            ));
                        }
                    }
                }
            }

            if !high_conf_edges.is_empty() {
                hydrate_missing_closure_entries(service, &high_conf_edges, state).await?;
                let units_by_target =
                    hydrate_closure_target_units(service, &high_conf_edges, state).await?;

                let mut admit_ctx = ClosureAdmissionContext {
                    visited_units: &mut visited_units,
                    visited_entries: &mut visited_entries,
                    blocked_entries: &mut blocked_entries,
                    claimed_groups: &mut claimed_groups,
                    slate_entry_keys: &mut slate_entry_keys,
                    slate_unit_ids: &mut slate_unit_ids,
                    current_slate_tokens: &mut current_slate_tokens,
                    seen_uncertain: &mut seen_uncertain,
                    next_frontier_units: &mut next_frontier_units,
                    admitted_unit_ids: None,
                    new_uncertain_hints_out: None,
                    undo_log: None,
                };
                for edge in high_conf_edges {
                    if admit_closure_target_edge(
                        edge,
                        hop,
                        req,
                        &units_by_target,
                        state,
                        query_signals,
                        budget,
                        &mut admit_ctx,
                        trace,
                    ) {
                        hop_added_any = true;
                    }
                }
            }

            if !batch.saturated {
                break;
            }
            if state.closure_added_entries.len() >= MAX_CLOSURE_ENTRIES && state.closure_truncated {
                break;
            }
            if current_limit >= CLOSURE_HOP_MAX_SCAN_LIMIT {
                if !state.closure_truncated {
                    state.closure_truncated = true;
                    trace
                        .diagnostics
                        .push("closure: hop_scan_saturated".to_string());
                }
                break;
            }
            current_limit = current_limit
                .saturating_mul(2)
                .min(CLOSURE_HOP_MAX_SCAN_LIMIT);
        }

        if hop_errored {
            break;
        }
        if hop_added_any {
            max_hop_reached = hop;
        }
        frontier_units = next_frontier_units;
        frontier_unprobed = !frontier_units.is_empty();
    }

    // Bounded frontier truncation probe: when BFS stops at `MAX_CLOSURE_DEPTH` or
    // `MAX_CLOSURE_ENTRIES` while `frontier_units` still has unprobed nodes, run a `LIMIT + 1`
    // saturation-aware continuation probe to detect whether valid unvisited successors exist
    // beyond the cap so the sufficiency gate never falsely claims `local_dependency_closure_complete`.
    if frontier_unprobed && !frontier_units.is_empty() {
        let truncation_reason = if state.closure_added_entries.len() >= MAX_CLOSURE_ENTRIES {
            "capacity_truncated"
        } else {
            "depth_truncated"
        };
        probe_truncated_frontier(
            service,
            &frontier_units,
            &active_scope_hash,
            &visited_units,
            &visited_entries,
            &blocked_entries,
            state,
            book_scope_by_name,
            &sensory_manifest_books,
            truncation_reason,
            &mut seen_uncertain,
            &mut seen_suppressed,
            &mut suppressed_diag_count,
            trace,
        )
        .await;
    }

    // Bounded conditional/dependency hint discovery for presented shared-specific-key
    // ambiguous sources (ONLY when a live Agent will adjudicate them; never auto-expanded and
    // never enabled on local/fallback paths).
    if has_runtime_agent {
        collect_ambiguous_source_hints_for_agent(
            service,
            state,
            book_scope_by_name,
            &sensory_manifest_books,
            &active_scope_hash,
            &visited_units,
            &visited_entries,
            &blocked_entries,
            &mut seen_uncertain,
            &mut seen_suppressed,
            &mut suppressed_diag_count,
            trace,
        )
        .await?;
    }

    trace.dependency_closure_hops = max_hop_reached;
    trace.dependency_closure_entries_added = state.closure_added_entries.len();
    trace.dependency_closure_suppressed_edges = seen_suppressed.len();
    trace.uncertain_dependency_edges_count = state.uncertain_dependency_hints.len();
    if trace.dependency_closure_entries_added > 0
        || trace.dependency_closure_suppressed_edges > 0
        || trace.uncertain_dependency_edges_count > 0
        || trace.conditional_edges_evaluated > 0
        || state.closure_truncated
    {
        trace.diagnostics.push(format!(
            "closure: hops={}, added_entries={}, suppressed_edges={}, uncertain_edges={}, cond_eval={}, cond_sat={}, cond_unsat={}, cond_unk={}, truncated={}",
            trace.dependency_closure_hops,
            trace.dependency_closure_entries_added,
            trace.dependency_closure_suppressed_edges,
            trace.uncertain_dependency_edges_count,
            trace.conditional_edges_evaluated,
            trace.conditional_edges_satisfied,
            trace.conditional_edges_unsatisfied,
            trace.conditional_edges_unknown,
            state.closure_truncated,
        ));
    }

    Ok(())
}

/// Hydrates and admits Agent-approved conditional edges, then continues bounded BFS strictly
/// along unconditional (`is_auto_expandable_in_closure()`) downstream edges.
///
/// Any nested conditional or uncertain downstream edge encountered during expansion is collected
/// into both `state.uncertain_dependency_hints` and the returned `Vec<UncertainDependencyHint>`
/// so a multi-step Agent can evaluate nested conditions on its next step.
#[allow(clippy::too_many_arguments)]
pub(super) async fn expand_approved_conditional_edges(
    service: &WorldCompilerService,
    req: &PlannedWorldContextRequest,
    approved_edges: &[CompiledDependencyEdge],
    state: &mut IndexedRetrievalState,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    query_signals: &QuerySignals,
    budget: usize,
    has_runtime_agent: bool,
    trace: &mut WorldCompilerTurnTrace,
) -> Result<(Vec<String>, Vec<UncertainDependencyHint>), ApplicationError> {
    expand_approved_conditional_edges_with_undo(
        service,
        req,
        approved_edges,
        state,
        book_scope_by_name,
        query_signals,
        budget,
        has_runtime_agent,
        None,
        trace,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn expand_approved_conditional_edges_with_undo(
    service: &WorldCompilerService,
    req: &PlannedWorldContextRequest,
    approved_edges: &[CompiledDependencyEdge],
    state: &mut IndexedRetrievalState,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    query_signals: &QuerySignals,
    budget: usize,
    _has_runtime_agent: bool,
    mut undo_log: Option<&mut ConditionalExpansionUndoLog>,
    trace: &mut WorldCompilerTurnTrace,
) -> Result<(Vec<String>, Vec<UncertainDependencyHint>), ApplicationError> {
    if approved_edges.is_empty() || budget == 0 {
        return Ok((Vec::new(), Vec::new()));
    }

    let live_scope_books: Vec<String> = state
        .header_by_key
        .keys()
        .filter(|(book, _)| book_scope_by_name.contains_key(book))
        .map(|(book, _)| book.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let active_scope_hash = compute_scope_hash(&live_scope_books);

    let sensory_manifest_books: HashSet<String> = state
        .manifests
        .iter()
        .filter(|m| m.book_role == "sensory_craft_pack")
        .map(|m| m.book_name.clone())
        .collect();

    let mut visited_units = HashSet::<UnitKey>::new();
    let mut visited_entries = HashSet::<EntryKey>::new();
    let mut blocked_entries = HashSet::<EntryKey>::new();
    let mut claimed_groups = HashMap::<String, EntryKey>::new();
    let mut slate_entry_keys = HashSet::<EntryKey>::new();
    let mut slate_unit_ids = HashSet::<String>::new();
    let mut current_slate_tokens = 0usize;

    for cand in &state.candidate_slate {
        let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
        slate_entry_keys.insert(entry_key.clone());
        slate_unit_ids.insert(cand.unit.unit_id.clone());
        current_slate_tokens = current_slate_tokens.saturating_add(cand.unit.token_count);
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
    // Keep cycle-tracking `visited_units` / `visited_entries` separate from `slate_unit_ids` /
    // `slate_entry_keys` so approved/downstream targets already sitting in `state.candidate_slate`
    // (e.g. from Step 1 vector recall) are still promoted, included in `newly_admitted_unit_ids`,
    // and traversed into downstream hops. Seed only the approved source units/entries to prevent
    // cycles jumping back into the originating source.
    for edge in approved_edges {
        if !edge.source_unit_id.is_empty() {
            visited_units.insert((
                edge.source_book.clone(),
                edge.source_uid,
                edge.source_unit_id.clone(),
            ));
        } else {
            visited_entries.insert((edge.source_book.clone(), edge.source_uid));
        }
    }

    let mut seen_uncertain: HashSet<UncertainDedupKey> = state
        .uncertain_dependency_hints
        .iter()
        .map(|h| {
            (
                h.edge.source_book.clone(),
                h.edge.source_uid,
                h.edge.source_unit_id.clone(),
                h.edge.target_book.clone(),
                h.edge.target_uid,
                h.edge.target_unit_id.clone(),
            )
        })
        .collect();
    let mut seen_suppressed = HashSet::<SuppressedDedupKey>::new();
    let mut suppressed_diag_count = 0usize;
    let mut newly_admitted_unit_ids = Vec::<String>::new();
    let mut new_uncertain_hints = Vec::<UncertainDependencyHint>::new();

    // Filter approved edges fail-closed before hydrating & admitting.
    let mut dedup_approved = HashSet::<TargetDedupKey>::new();
    let mut valid_approved = Vec::<CompiledDependencyEdge>::new();
    for edge in approved_edges {
        if !book_scope_by_name.contains_key(&edge.target_book)
            || is_self_loop(edge)
            || edge.is_suppressed_in_closure()
        {
            continue;
        }
        let target_key = (edge.target_book.clone(), edge.target_uid);
        if is_edge_target_visited(edge, &visited_units, &visited_entries, &blocked_entries) {
            continue;
        }
        if !is_eligible_unvisited_target(
            &target_key,
            state,
            book_scope_by_name,
            &sensory_manifest_books,
        ) {
            continue;
        }
        let dedup_key = (
            edge.target_book.clone(),
            edge.target_uid,
            edge.target_unit_id.clone(),
        );
        if dedup_approved.insert(dedup_key) {
            valid_approved.push(edge.clone());
        }
    }

    if valid_approved.is_empty() {
        return Ok((newly_admitted_unit_ids, new_uncertain_hints));
    }

    hydrate_missing_closure_entries(service, &valid_approved, state).await?;
    let approved_units_by_target =
        hydrate_closure_target_units(service, &valid_approved, state).await?;

    let mut frontier_units = Vec::<UnitKey>::new();
    let mut approved_admitted_any = false;
    {
        let mut admit_ctx = ClosureAdmissionContext {
            visited_units: &mut visited_units,
            visited_entries: &mut visited_entries,
            blocked_entries: &mut blocked_entries,
            claimed_groups: &mut claimed_groups,
            slate_entry_keys: &mut slate_entry_keys,
            slate_unit_ids: &mut slate_unit_ids,
            current_slate_tokens: &mut current_slate_tokens,
            seen_uncertain: &mut seen_uncertain,
            next_frontier_units: &mut frontier_units,
            admitted_unit_ids: Some(&mut newly_admitted_unit_ids),
            new_uncertain_hints_out: Some(&mut new_uncertain_hints),
            undo_log: undo_log.as_deref_mut(),
        };
        for edge in valid_approved {
            if admit_closure_target_edge(
                edge,
                1,
                req,
                &approved_units_by_target,
                state,
                query_signals,
                budget,
                &mut admit_ctx,
                trace,
            ) {
                approved_admitted_any = true;
            }
        }
    }

    let mut hops_executed = usize::from(approved_admitted_any);

    // Bounded downstream BFS strictly along UNCONDITIONAL (`is_auto_expandable_in_closure()`)
    // edges from newly admitted targets. Any downstream conditional or uncertain edge is surfaced
    // in `new_uncertain_hints` for multi-step Agent evaluation instead of auto-expanding.
    for downstream_hop in 2..=MAX_CLOSURE_DEPTH {
        if frontier_units.is_empty() || state.closure_added_entries.len() >= MAX_CLOSURE_ENTRIES {
            break;
        }

        let frontier_entries = unique_frontier_entries(&frontier_units);
        let mut next_frontier_units = Vec::<UnitKey>::new();
        let mut hop_added_any = false;
        let mut seen_hop_auto_targets = HashSet::<TargetDedupKey>::new();
        let mut seen_hop_conditional_edges = HashSet::<UncertainDedupKey>::new();
        let mut current_limit = CLOSURE_HOP_INITIAL_LIMIT;
        let mut hop_errored = false;

        loop {
            let batch = match fetch_dependencies_with_saturation(
                service,
                &frontier_entries,
                &frontier_units,
                &active_scope_hash,
                current_limit,
            )
            .await
            {
                Ok(batch) => batch,
                Err(err) => {
                    let safe_err = sanitize_error_for_log(&err);
                    if let Some(undo) = undo_log.as_deref_mut() {
                        undo.record_closure_truncated(state);
                    }
                    state.closure_truncated = true;
                    trace.diagnostics.push(format!(
                        "planner approved_closure_list_dependencies_error: {safe_err}"
                    ));
                    hop_errored = true;
                    break;
                }
            };

            if batch.edges.is_empty() {
                break;
            }

            let sorted_edges = filter_and_sort_dependency_edges(batch.edges, &frontier_units);
            let mut high_conf_edges = Vec::<CompiledDependencyEdge>::new();
            let mut uncertain_edges = Vec::<CompiledDependencyEdge>::new();

            for edge in sorted_edges {
                if !book_scope_by_name.contains_key(&edge.target_book) || is_self_loop(&edge) {
                    continue;
                }

                if edge.is_suppressed_in_closure() {
                    record_suppressed_edge(
                        &edge,
                        &mut seen_suppressed,
                        &mut suppressed_diag_count,
                        state,
                        undo_log.as_deref_mut(),
                        trace,
                    );
                    continue;
                }

                let target_key = (edge.target_book.clone(), edge.target_uid);
                if is_edge_target_visited(&edge, &visited_units, &visited_entries, &blocked_entries)
                {
                    let target_already_in_slate = if edge.target_unit_id.is_empty() {
                        slate_entry_keys.contains(&target_key)
                    } else {
                        slate_unit_ids.contains(&edge.target_unit_id)
                    };
                    if edge.is_auto_expandable_in_closure() && target_already_in_slate {
                        record_resolved_mention(
                            &edge,
                            &target_key,
                            &mut state.resolved_closure_mentions,
                            undo_log.as_deref_mut(),
                        );
                    }
                    continue;
                }

                if !is_eligible_unvisited_target(
                    &target_key,
                    state,
                    book_scope_by_name,
                    &sensory_manifest_books,
                ) {
                    continue;
                }

                let target_dedup_key = (
                    edge.target_book.clone(),
                    edge.target_uid,
                    edge.target_unit_id.clone(),
                );

                if edge.is_auto_expandable_in_closure() {
                    if !seen_hop_auto_targets.insert(target_dedup_key) {
                        continue;
                    }
                    high_conf_edges.push(edge);
                } else if edge.is_conditional_positive() || edge.is_uncertain_for_agent() {
                    if seen_hop_auto_targets.contains(&target_dedup_key) {
                        continue;
                    }
                    let edge_dedup_key: UncertainDedupKey = (
                        edge.source_book.clone(),
                        edge.source_uid,
                        edge.source_unit_id.clone(),
                        edge.target_book.clone(),
                        edge.target_uid,
                        edge.target_unit_id.clone(),
                    );
                    if !seen_hop_conditional_edges.insert(edge_dedup_key) {
                        continue;
                    }
                    uncertain_edges.push(edge);
                }
            }

            if state.use_coarse_prefilter && !uncertain_edges.is_empty() {
                hydrate_missing_closure_entries(service, &uncertain_edges, state).await?;
            }

            for edge in uncertain_edges {
                let target_key = (edge.target_book.clone(), edge.target_uid);
                let Some(header) = state.header_by_key.get(&target_key) else {
                    continue;
                };
                let Some(rec) = state.fg_entries.get(&target_key) else {
                    continue;
                };
                if !is_valid_closure_entry_record(rec, header, &state.mandatory_active_entries) {
                    continue;
                }
                let reason = uncertain_edge_reason(&edge);
                let mut hints_out_opt = Some(&mut new_uncertain_hints);
                record_uncertain_hint(
                    edge,
                    reason,
                    &mut seen_uncertain,
                    state,
                    &mut hints_out_opt,
                    undo_log.as_deref_mut(),
                );
            }

            if !high_conf_edges.is_empty() {
                hydrate_missing_closure_entries(service, &high_conf_edges, state).await?;
                let units_by_target =
                    hydrate_closure_target_units(service, &high_conf_edges, state).await?;

                let mut admit_ctx = ClosureAdmissionContext {
                    visited_units: &mut visited_units,
                    visited_entries: &mut visited_entries,
                    blocked_entries: &mut blocked_entries,
                    claimed_groups: &mut claimed_groups,
                    slate_entry_keys: &mut slate_entry_keys,
                    slate_unit_ids: &mut slate_unit_ids,
                    current_slate_tokens: &mut current_slate_tokens,
                    seen_uncertain: &mut seen_uncertain,
                    next_frontier_units: &mut next_frontier_units,
                    admitted_unit_ids: Some(&mut newly_admitted_unit_ids),
                    new_uncertain_hints_out: Some(&mut new_uncertain_hints),
                    undo_log: undo_log.as_deref_mut(),
                };
                for edge in high_conf_edges {
                    if admit_closure_target_edge(
                        edge,
                        downstream_hop,
                        req,
                        &units_by_target,
                        state,
                        query_signals,
                        budget,
                        &mut admit_ctx,
                        trace,
                    ) {
                        hop_added_any = true;
                    }
                }
            }

            if !batch.saturated {
                break;
            }
            if state.closure_added_entries.len() >= MAX_CLOSURE_ENTRIES && state.closure_truncated {
                break;
            }
            if current_limit >= CLOSURE_HOP_MAX_SCAN_LIMIT {
                if !state.closure_truncated {
                    if let Some(undo) = undo_log.as_deref_mut() {
                        undo.record_closure_truncated(state);
                    }
                    state.closure_truncated = true;
                    trace
                        .diagnostics
                        .push("closure: approved_hop_scan_saturated".to_string());
                }
                break;
            }
            current_limit = current_limit
                .saturating_mul(2)
                .min(CLOSURE_HOP_MAX_SCAN_LIMIT);
        }

        if hop_errored {
            break;
        }
        if hop_added_any {
            hops_executed = hops_executed.saturating_add(1);
        }
        frontier_units = next_frontier_units;
    }

    trace.dependency_closure_hops = trace.dependency_closure_hops.saturating_add(hops_executed);
    trace.dependency_closure_entries_added = state.closure_added_entries.len();
    trace.dependency_closure_suppressed_edges = trace
        .dependency_closure_suppressed_edges
        .saturating_add(seen_suppressed.len());
    trace.uncertain_dependency_edges_count = state.uncertain_dependency_hints.len();
    trace.candidate_unit_count = state.candidate_slate.len();

    Ok((newly_admitted_unit_ids, new_uncertain_hints))
}
