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
    CompiledDependencyEdge, CompiledEntryRecord, CompiledUnit, DEPENDENCY_CLOSURE_HIGH_CONFIDENCE,
    DEPENDENCY_UNCERTAIN_MIN_CONFIDENCE, DependencyRelation, EntryAudience, EntrySemanticRole,
    WORLD_IR_VERSION, compute_scope_hash, has_dynamic_ejs_logic, normalize_entity_token,
};
use tt_ports::repositories::world_info_repository::WorldEntryHeader;

use super::super::WorldCompilerService;
use super::super::llm_client::sanitize_error_for_log;
use super::admission::{DYNAMIC_EJS_RUNTIME_MARKER, is_candidate_admissible};
use super::retrieval::{
    CandidateEval, CandidateReason, EntryKey, IndexedRetrievalState, UncertainDependencyHint,
    apply_ambiguous_only_router_guard, evaluate_router_lookup_unit_candidate, header_looks_sensory,
    is_pinned_turn_contract,
};
use super::signals::QuerySignals;
use super::{PlannedWorldContextRequest, WorldCompilerTurnTrace};

const MAX_CLOSURE_DEPTH: usize = 4;
const MAX_CLOSURE_ENTRIES: usize = 12;
const MAX_CLOSURE_UNITS_PER_ENTRY: usize = 4;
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

fn record_suppressed_edge(
    edge: &CompiledDependencyEdge,
    seen_suppressed: &mut HashSet<SuppressedDedupKey>,
    suppressed_diag_count: &mut usize,
    state: &mut IndexedRetrievalState,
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
            state.suppressed_closure_mentions.insert((
                edge.source_book.clone(),
                edge.source_uid,
                edge.source_unit_id.clone(),
                mention_norm,
            ));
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
    let mut seen_probe_uncertain_targets = HashSet::<TargetDedupKey>::new();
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
                record_suppressed_edge(&edge, seen_suppressed, suppressed_diag_count, state, trace);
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
            } else if edge.is_uncertain_for_agent() {
                if !seen_probe_uncertain_targets.insert(target_dedup_key) {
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
) {
    let mention_norm = normalize_entity_token(&edge.matched_mention);
    if !mention_norm.is_empty() {
        resolved_closure_mentions.insert(
            ((edge.source_book.clone(), edge.source_uid), mention_norm),
            target_key.clone(),
        );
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
    for unit in units {
        if !unit.exclusive_group.is_empty() && !groups.contains(&unit.exclusive_group) {
            groups.push(unit.exclusive_group.clone());
        }
    }
    groups
}

/// Expands `state.candidate_slate` via bounded, cycle-safe, unit-to-unit & polarity-aware BFS
/// over persisted `world_ir_dependencies` edges in the active mounted scope.
#[allow(clippy::too_many_arguments)]
pub(super) async fn expand_local_dependency_closure(
    service: &WorldCompilerService,
    req: &PlannedWorldContextRequest,
    state: &mut IndexedRetrievalState,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    query_signals: &QuerySignals,
    budget: usize,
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

    if frontier_units.is_empty() {
        return Ok(());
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
        let mut seen_hop_targets = HashSet::<TargetDedupKey>::new();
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
                if !seen_hop_targets.insert(target_dedup_key) {
                    continue;
                }

                if edge.is_auto_expandable_in_closure() {
                    high_conf_edges.push(edge);
                } else if edge.is_uncertain_for_agent() {
                    uncertain_edges.push(edge);
                }
            }

            if state.use_coarse_prefilter && !uncertain_edges.is_empty() {
                let mut missing_uncertain = Vec::<EntryKey>::new();
                let mut seen_missing_uncertain = HashSet::<EntryKey>::new();
                for edge in &uncertain_edges {
                    let target_key = (edge.target_book.clone(), edge.target_uid);
                    if !state.fg_entries.contains_key(&target_key)
                        && seen_missing_uncertain.insert(target_key.clone())
                    {
                        missing_uncertain.push(target_key);
                    }
                }
                if !missing_uncertain.is_empty() {
                    let fetched = service
                        .world_compiler_repository()
                        .list_compiled_entries_for_keys(&missing_uncertain)
                        .await?;
                    for rec in fetched {
                        let key = (rec.book_name.clone(), rec.uid);
                        let Some(header) = state.header_by_key.get(&key) else {
                            continue;
                        };
                        if is_valid_closure_entry_record(
                            &rec,
                            header,
                            &state.mandatory_active_entries,
                        ) {
                            state.fg_entries.insert(key, rec);
                        }
                    }
                }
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

            if !high_conf_edges.is_empty() {
                // Batch-hydrate missing CompiledEntryRecords for this hop's high-confidence targets.
                let mut missing_entry_keys = Vec::<EntryKey>::new();
                let mut seen_missing_entries = HashSet::<EntryKey>::new();
                for edge in &high_conf_edges {
                    let target_key = (edge.target_book.clone(), edge.target_uid);
                    if !state.fg_entries.contains_key(&target_key)
                        && seen_missing_entries.insert(target_key.clone())
                    {
                        missing_entry_keys.push(target_key);
                    }
                }
                if !missing_entry_keys.is_empty() {
                    let fetched_entries = service
                        .world_compiler_repository()
                        .list_compiled_entries_for_keys(&missing_entry_keys)
                        .await?;
                    for rec in fetched_entries {
                        let key = (rec.book_name.clone(), rec.uid);
                        let Some(header) = state.header_by_key.get(&key) else {
                            continue;
                        };
                        if is_valid_closure_entry_record(
                            &rec,
                            header,
                            &state.mandatory_active_entries,
                        ) {
                            state.fg_entries.insert(key, rec);
                        }
                    }
                }

                // Batch-hydrate missing CompiledUnits for validated high-confidence targets.
                let mut units_by_target = HashMap::<EntryKey, Vec<CompiledUnit>>::new();
                let mut missing_unit_keys = Vec::<EntryKey>::new();
                let mut seen_missing_units = HashSet::<EntryKey>::new();
                for edge in &high_conf_edges {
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
                    if !is_valid_closure_entry_record(rec, header, &state.mandatory_active_entries)
                    {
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

                for edge in high_conf_edges {
                    let target_key = (edge.target_book.clone(), edge.target_uid);
                    if is_edge_target_visited(
                        &edge,
                        &visited_units,
                        &visited_entries,
                        &blocked_entries,
                    ) {
                        continue;
                    }
                    if state.closure_added_entries.len() >= MAX_CLOSURE_ENTRIES
                        && !state.closure_added_entries.contains(&target_key)
                    {
                        if let Some(header) = state.header_by_key.get(&target_key)
                            && let Some(rec) = state.fg_entries.get(&target_key)
                            && is_valid_closure_entry_record(
                                rec,
                                header,
                                &state.mandatory_active_entries,
                            )
                            && units_by_target
                                .get(&target_key)
                                .is_some_and(|units| !units.is_empty())
                        {
                            state.closure_truncated = true;
                            push_uncertain_hint_unique(
                                edge,
                                "capacity_truncated",
                                &mut seen_uncertain,
                                &mut state.uncertain_dependency_hints,
                            );
                        }
                        continue;
                    }

                    let Some(header) = state.header_by_key.get(&target_key).cloned() else {
                        blocked_entries.insert(target_key);
                        continue;
                    };
                    let Some(rec) = state.fg_entries.get(&target_key).cloned() else {
                        blocked_entries.insert(target_key);
                        continue;
                    };
                    if !is_valid_closure_entry_record(
                        &rec,
                        &header,
                        &state.mandatory_active_entries,
                    ) {
                        blocked_entries.insert(target_key);
                        continue;
                    }

                    let Some(entry_units) = units_by_target.get(&target_key) else {
                        blocked_entries.insert(target_key);
                        continue;
                    };
                    if entry_units.is_empty() {
                        blocked_entries.insert(target_key);
                        continue;
                    }

                    // Dynamic EJS admission parity: never admit unevaluated dynamic EJS without a runtime pass.
                    let entry_is_dynamic_ejs = rec.requires_runtime_eval
                        || entry_units.iter().any(|u| {
                            u.requires_runtime_eval
                                || u.compact_text.contains(DYNAMIC_EJS_RUNTIME_MARKER)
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
                        blocked_entries.insert(target_key);
                        continue;
                    }

                    // Mutual-exclusivity conflict check against currently loaded slate entries.
                    let target_groups =
                        collect_entry_exclusive_groups(&target_key, entry_units, state);
                    if let Some(conflict_group) = target_groups.iter().find(|group| {
                        claimed_groups.get(*group).is_some_and(|winner| {
                            state
                                .exclusivity_index
                                .conflicts(group, winner, &target_key)
                        })
                    }) {
                        trace.diagnostics.push(format!(
                            "closure_exclusivity_conflict_deferred: {}#{} (group={conflict_group})",
                            target_key.0, target_key.1
                        ));
                        push_uncertain_hint_unique(
                            edge,
                            "exclusivity_conflict",
                            &mut seen_uncertain,
                            &mut state.uncertain_dependency_hints,
                        );
                        blocked_entries.insert(target_key);
                        continue;
                    }

                    // Target-unit precision: admit ONLY the exact referenced unit when
                    // `target_unit_id` is non-empty; fail closed (never admit arbitrary
                    // fallback sibling units) if a re-split invalidated that unit ID.
                    // Legacy entry-level (`target_unit_id == ""`) edges retain bounded
                    // entry-level selection up to `MAX_CLOSURE_UNITS_PER_ENTRY`.
                    let precise_unit_target = !edge.target_unit_id.is_empty();
                    let selected_units: Vec<CompiledUnit> = if precise_unit_target {
                        let target_unit_key = (
                            target_key.0.clone(),
                            target_key.1,
                            edge.target_unit_id.clone(),
                        );
                        if visited_units.contains(&target_unit_key) {
                            if slate_unit_ids.contains(&edge.target_unit_id) {
                                record_resolved_mention(
                                    &edge,
                                    &target_key,
                                    &mut state.resolved_closure_mentions,
                                );
                            }
                            continue;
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
                            push_uncertain_hint_unique(
                                edge,
                                "stale_target_unit_missing",
                                &mut seen_uncertain,
                                &mut state.uncertain_dependency_hints,
                            );
                            visited_units.insert(target_unit_key);
                            continue;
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

                    let mut admissible_evals =
                        Vec::<CandidateEval>::with_capacity(selected_units.len());
                    for unit in selected_units {
                        let mut eval =
                            if let Some(existing) = state.candidates_by_id.get(&unit.unit_id) {
                                existing.clone()
                            } else {
                                evaluate_router_lookup_unit_candidate(
                                    &unit,
                                    &rec,
                                    &header,
                                    state,
                                    query_signals,
                                )
                            };
                        apply_ambiguous_only_router_guard(&mut eval, &header, state);

                        // Strictly preserve quarantine & unfocused sensory gates before tagging closure.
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
                            visited_units.insert((
                                target_key.0.clone(),
                                target_key.1,
                                edge.target_unit_id.clone(),
                            ));
                        } else {
                            visited_entries.insert(target_key);
                        }
                        continue;
                    }

                    // Remaining token headroom check against turn budget.
                    let added_tokens: usize = admissible_evals
                        .iter()
                        .filter(|e| !slate_unit_ids.contains(&e.unit.unit_id))
                        .fold(0usize, |acc, e| acc.saturating_add(e.unit.token_count));
                    if current_slate_tokens.saturating_add(added_tokens) > budget {
                        trace.diagnostics.push(format!(
                            "closure_budget_deferred: {}#{} (+{}t, current={}t, budget={}t)",
                            target_key.0, target_key.1, added_tokens, current_slate_tokens, budget
                        ));
                        let deferred_target_unit_id = edge.target_unit_id.clone();
                        push_uncertain_hint_unique(
                            edge,
                            "budget_pressure",
                            &mut seen_uncertain,
                            &mut state.uncertain_dependency_hints,
                        );
                        if precise_unit_target {
                            visited_units.insert((
                                target_key.0.clone(),
                                target_key.1,
                                deferred_target_unit_id,
                            ));
                        } else {
                            visited_entries.insert(target_key);
                        }
                        continue;
                    }

                    // Commit admitted target units into `state` and push ONLY admitted unit IDs
                    // onto `next_frontier_units` & `visited_units`.
                    for eval in admissible_evals {
                        let unit_id = eval.unit.unit_id.clone();
                        let entry_total_tokens = eval.entry_total_tokens;
                        state.candidates_by_id.insert(unit_id.clone(), eval.clone());
                        let entry_unit_ids = state
                            .unit_ids_by_entry
                            .entry(target_key.clone())
                            .or_default();
                        if !entry_unit_ids.contains(&unit_id) {
                            entry_unit_ids.push(unit_id.clone());
                            let cands = &state.candidates_by_id;
                            entry_unit_ids.sort_by(|a, b| {
                                let a_start =
                                    cands.get(a).map_or(usize::MAX, |c| c.unit.byte_start);
                                let b_start =
                                    cands.get(b).map_or(usize::MAX, |c| c.unit.byte_start);
                                a_start.cmp(&b_start).then_with(|| a.cmp(b))
                            });
                        }
                        state
                            .entry_total_tokens_by_key
                            .entry(target_key.clone())
                            .and_modify(|tot| *tot = (*tot).max(entry_total_tokens))
                            .or_insert(entry_total_tokens);

                        if slate_unit_ids.insert(unit_id.clone()) {
                            current_slate_tokens =
                                current_slate_tokens.saturating_add(eval.unit.token_count);
                            state.candidate_slate.push(eval);
                        } else if let Some(slot) = state
                            .candidate_slate
                            .iter_mut()
                            .find(|c| c.unit.unit_id == unit_id)
                        {
                            *slot = eval;
                        }

                        let admitted_unit_key = (target_key.0.clone(), target_key.1, unit_id);
                        if visited_units.insert(admitted_unit_key.clone()) {
                            next_frontier_units.push(admitted_unit_key);
                        }
                    }

                    if precise_unit_target {
                        visited_units.insert((
                            target_key.0.clone(),
                            target_key.1,
                            edge.target_unit_id.clone(),
                        ));
                    }
                    visited_entries.insert(target_key.clone());

                    for group in target_groups {
                        claimed_groups
                            .entry(group)
                            .or_insert_with(|| target_key.clone());
                    }
                    record_resolved_mention(
                        &edge,
                        &target_key,
                        &mut state.resolved_closure_mentions,
                    );
                    slate_entry_keys.insert(target_key.clone());
                    state.closure_added_entries.insert(target_key);
                    hop_added_any = true;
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

    trace.dependency_closure_hops = max_hop_reached;
    trace.dependency_closure_entries_added = state.closure_added_entries.len();
    trace.dependency_closure_suppressed_edges = seen_suppressed.len();
    trace.uncertain_dependency_edges_count = state.uncertain_dependency_hints.len();
    if trace.dependency_closure_entries_added > 0
        || trace.dependency_closure_suppressed_edges > 0
        || trace.uncertain_dependency_edges_count > 0
        || state.closure_truncated
    {
        trace.diagnostics.push(format!(
            "closure: hops={}, added_entries={}, suppressed_edges={}, uncertain_edges={}, truncated={}",
            trace.dependency_closure_hops,
            trace.dependency_closure_entries_added,
            trace.dependency_closure_suppressed_edges,
            trace.uncertain_dependency_edges_count,
            state.closure_truncated,
        ));
    }

    Ok(())
}
