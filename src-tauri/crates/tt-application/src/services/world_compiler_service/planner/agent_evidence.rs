//! Optional turn-local sources and evidence. Numbering is shared with the ranked slate;
//! a catalog title never selects a source or lifts an activation condition.

use std::collections::{BTreeSet, HashMap, HashSet};

use tt_domain::models::world_info::compiler::{CompiledUnit, UnitKind};

use super::super::signals::{TurnContinuityMode, extract_meaningful_terms, normalize_minimal_ack};
use super::{
    ApplicationError, CachedCandidateRow, CandidateEval, CandidateReason, EntryKey,
    IndexedRetrievalState, QuerySignals, WorldCompilerService, WorldEntry,
    check_agent_candidate_admissible, collapse_whitespace, estimate_tokens_fast,
    evaluate_router_lookup_unit_candidate, has_dynamic_ejs_logic, is_agent_visible_sibling_unit,
    is_compressed_mechanics_unit, is_compressed_unit, is_gameplay_mechanics_unit,
    is_unit_dynamic_for_observation, is_valid_live_entry,
    render_initial_candidate_title_and_summary,
};

use super::super::retrieval::{
    LARGE_CONSTANT_ENCYCLOPEDIA_TOKEN_THRESHOLD, is_large_constant_non_contract,
    propagate_entry_dynamic_ejs_flags,
};
use super::{
    OfferSource, TurnMemoryLookupOutcome, collect_sensory_manifest_books,
    is_header_eligible_for_agent_discovery, is_specific_dependency_term,
    is_valid_lookup_entry_record, text_contains_dependency_term, truncate_to_token_budget,
};

#[derive(Debug)]
struct Target {
    source: OfferSource,
    key: EntryKey,
    unit_id: String,
    rank: usize,
}

// Only a unique, specific identity can establish a missing object. Neither a semantic
// neighbor nor a previous assistant line is evidence of a current user key match.
fn object_targets(state: &IndexedRetrievalState, query: &QuerySignals) -> Vec<Target> {
    let action = normalize_minimal_ack(&query.user_lower);
    let assistant = if query.allow_continuation_assistant_carryover
        && query.dismissed_clause_lower.is_empty()
        && !state
            .candidate_slate
            .iter()
            .any(|c| !c.matched_current_user_keys.is_empty())
        && !action.is_empty()
        && !super::ZERO_HIT_RESCUE_ACK_FILLERS.contains(&action.as_str())
    {
        let text = &query.last_assistant_lower;
        &text[text.char_indices().rev().nth(511).map_or(0, |(i, _)| i)..]
    } else {
        ""
    };
    let mut mentions = HashMap::<String, Option<Target>>::new();
    let mut has_subject = false;
    let mut covered = Vec::new();
    let present: HashSet<_> = state
        .candidate_slate
        .iter()
        .map(|c| (c.unit.book_name.as_str(), c.unit.uid))
        .collect();
    let mut record = |book: &str, uid: i64, raw: &str, unit_id: &str| {
        let term = raw.trim().to_lowercase();
        if term.is_empty() {
            return;
        }
        let source = if text_contains_dependency_term(&query.user_lower, &term) {
            OfferSource::CurrentObject
        } else if text_contains_dependency_term(assistant, &term)
            && !text_contains_dependency_term(&query.last_user_lower, &term)
        {
            OfferSource::Assistant
        } else {
            return;
        };
        if !is_specific_dependency_term(raw, state)
            || text_contains_dependency_term(&query.dismissed_clause_lower, &term)
        {
            return;
        }
        has_subject |= source == OfferSource::CurrentObject;
        if present.contains(&(book, uid)) {
            covered.push(term);
            return;
        }
        let key = (book.to_owned(), uid);
        if state.ineligible_entries.contains(&key) {
            return;
        }
        let rank = term.chars().count()
            + if source == OfferSource::Assistant {
                assistant.rfind(&term).unwrap_or_default()
            } else {
                0
            };
        mentions
            .entry(term)
            .and_modify(|hit| {
                if let Some(old) = hit {
                    if old.key != key {
                        *hit = None;
                    } else if old.unit_id.is_empty() {
                        old.unit_id = unit_id.to_owned();
                    }
                }
            })
            .or_insert_with(|| {
                Some(Target {
                    source,
                    key,
                    unit_id: unit_id.to_owned(),
                    rank,
                })
            });
    };
    // Exact matches can fall out of a bounded slate even without a compiled alias.
    for ((book, uid), hits) in &state.entry_specific_keys {
        for key in &hits.current_user_keys {
            if !super::is_js_regex_key(key) {
                record(book, *uid, key, "");
            }
        }
    }
    for alias in &state.compiled_aliases {
        if alias.alias_source != "secondary_key" {
            record(
                &alias.book_name,
                alias.uid,
                &alias.alias_raw,
                &alias.unit_id,
            );
        }
    }
    // Some locally compiled books have no alias index yet. Native user matching already
    // handled their keys; here only recover identities introduced by the narrator.
    if !assistant.is_empty() {
        for h in &state.live_headers {
            for key in &h.keys {
                for part in super::split_compound_world_key(key) {
                    if !super::is_js_regex_key(part) {
                        record(&h.book_name, h.uid, part, "");
                    }
                }
            }
        }
    }
    mentions
        .into_iter()
        .filter_map(|(term, hit)| {
            let target = hit?;
            if (has_subject && target.source == OfferSource::Assistant)
                || covered.iter().any(|name| name.contains(&term))
            {
                return None;
            }
            Some(target)
        })
        .collect()
}

// Only cold entries outside the coarse pool need I/O. Reuse the normal foreground,
// digest, dynamic-entry and exclusivity checks before exposing even a title.
async fn hydrate_targets(
    service: &WorldCompilerService,
    state: &mut IndexedRetrievalState,
    keys: &[EntryKey],
) -> Result<(), ApplicationError> {
    if keys.is_empty() {
        return Ok(());
    }
    let repo = service.world_compiler_repository();
    let mut entries = HashMap::new();
    for rec in repo.list_compiled_entries_for_keys(keys).await? {
        let key = (rec.book_name.clone(), rec.uid);
        if keys.contains(&key)
            && state
                .header_by_key
                .get(&key)
                .is_some_and(|h| is_valid_lookup_entry_record(&rec, h))
        {
            entries.insert(key, rec);
        }
    }
    if entries.is_empty() {
        return Ok(());
    }
    let valid: Vec<_> = keys
        .iter()
        .filter(|k| entries.contains_key(*k))
        .cloned()
        .collect();
    let mut units = repo.list_compiled_units_for_entries(&valid).await?;
    units.retain(|u| {
        entries
            .get(&(u.book_name.clone(), u.uid))
            .is_some_and(|r| r.content_sha256 == u.content_sha256)
    });
    propagate_entry_dynamic_ejs_flags(&mut entries, &mut units);
    state
        .exclusivity_index
        .ingest_units(&units, &state.header_by_key);
    state.fg_entries.extend(entries);
    for unit in units {
        let key = (unit.book_name.clone(), unit.uid);
        state
            .raw_units_by_entry
            .entry(key)
            .or_default()
            .push(state.raw_fg_units.len());
        state.raw_fg_units.push(unit);
    }
    Ok(())
}

async fn resolve_targets(
    service: &WorldCompilerService,
    state: &mut IndexedRetrievalState,
    query: &QuerySignals,
    mut targets: Vec<Target>,
) -> Result<Vec<(OfferSource, CandidateEval)>, ApplicationError> {
    if targets.is_empty() {
        return Ok(Vec::new());
    }
    let sensory = collect_sensory_manifest_books(state);
    targets.sort_by(|a, b| {
        a.source
            .cmp(&b.source)
            .then(b.rank.cmp(&a.rank))
            .then(a.key.cmp(&b.key))
            .then(a.unit_id.cmp(&b.unit_id))
    });
    let mut seen = HashSet::new();
    targets.retain(|t| {
        state
            .header_by_key
            .get(&t.key)
            .is_some_and(|h| is_header_eligible_for_agent_discovery(h, state, &sensory))
            && !state.uncertain_dependency_hints.iter().any(|hint| {
                hint.edge.target_uid == t.key.1
                    && hint.edge.target_book == t.key.0
                    && hint.edge.has_activation_condition()
                    && !state.closure_added_entries.contains(&t.key)
            })
            && seen.insert(t.key.clone())
    });
    targets.truncate(8);
    let cold: Vec<_> = targets
        .iter()
        .filter(|t| !state.fg_entries.contains_key(&t.key))
        .map(|t| t.key.clone())
        .collect();
    hydrate_targets(service, state, &cold).await?;
    let mut offers = Vec::new();
    for t in targets {
        let Some(rec) = state.fg_entries.get(&t.key) else {
            continue;
        };
        if rec.requires_runtime_eval {
            continue;
        }
        let units = state
            .raw_units_by_entry
            .get(&t.key)
            .into_iter()
            .flatten()
            .map(|&i| &state.raw_fg_units[i])
            .chain(
                state
                    .unit_ids_by_entry
                    .get(&t.key)
                    .into_iter()
                    .flatten()
                    .filter_map(|id| state.candidates_by_id.get(id).map(|c| &c.unit)),
            );
        let Some(unit) = units
            .filter(|u| {
                u.content_sha256 == rec.content_sha256
                    && (t.unit_id.is_empty() || u.unit_id == t.unit_id)
                    && (u.unit_kind != UnitKind::SkillDirective
                        || (t.source == OfferSource::Carryover && !super::is_turn_contract_unit(u)))
                    && !is_unit_dynamic_for_observation(u)
                    && !has_dynamic_ejs_logic(&u.title)
            })
            .min_by_key(|u| {
                (
                    state
                        .fts_unit_ranks
                        .get(&u.unit_id)
                        .copied()
                        .unwrap_or(usize::MAX),
                    u.facet != "core",
                    u.byte_start,
                    &u.unit_id,
                )
            })
        else {
            continue;
        };
        let Some(cand) = visible_chapter(unit, &t.key, state, query) else {
            continue;
        };
        if cand.is_quarantined_ambiguous()
            || (cand.unit.unit_kind == UnitKind::SkillDirective
                && (has_dynamic_ejs_logic(&unit.activation_condition)
                    || has_dynamic_ejs_logic(&unit.termination_condition)))
            || (t.source == OfferSource::Catalog && !is_large_constant_non_contract(&cand))
        {
            continue;
        }
        offers.push((t.source, cand));
    }
    Ok(offers)
}

pub(in super::super) async fn prepare_turn_offers(
    service: &WorldCompilerService,
    state: &mut IndexedRetrievalState,
    query: &QuerySignals,
    prior: Option<&TurnMemoryLookupOutcome>,
) -> Result<(), ApplicationError> {
    if query.user_lower.trim().is_empty() {
        return Ok(());
    }
    let mut targets = object_targets(state, query);
    if let Some(TurnMemoryLookupOutcome::Hit(hit)) = prior
        && query.turn_mode != TurnContinuityMode::TopicPivot
        && query.dismissed_clause_lower.is_empty()
        && (query.turn_mode != TurnContinuityMode::Continuation
            || query.allow_continuation_assistant_carryover)
    {
        for active in &hit.active_static_units {
            if state
                .candidate_slate
                .iter()
                .any(|c| c.unit.unit_id == active.unit_id)
            {
                continue;
            }
            targets.push(Target {
                source: OfferSource::Carryover,
                key: active.entry.clone(),
                unit_id: active.unit_id.clone(),
                rank: active.priority,
            });
        }
    }
    state.turn_offers = resolve_targets(service, state, query, targets).await?;
    Ok(())
}

pub(super) async fn catalog(
    service: &WorldCompilerService,
    state: &mut IndexedRetrievalState,
    query: &QuerySignals,
) -> Result<Vec<(OfferSource, CandidateEval)>, ApplicationError> {
    let present: HashSet<_> = state
        .candidate_slate
        .iter()
        .chain(state.turn_offers.iter().map(|(_, c)| c))
        .map(|c| (c.unit.book_name.as_str(), c.unit.uid))
        .collect();
    let mut targets = Vec::new();
    for h in &state.live_headers {
        if !h.constant || h.disabled || present.contains(&(h.book_name.as_str(), h.uid)) {
            continue;
        }
        let key = (h.book_name.clone(), h.uid);
        if state.mandatory_active_entries.contains(&key)
            || h.token_count.max(
                state
                    .entry_total_tokens_by_key
                    .get(&key)
                    .copied()
                    .unwrap_or(0),
            ) <= LARGE_CONSTANT_ENCYCLOPEDIA_TOKEN_THRESHOLD
        {
            continue;
        }
        let rank = usize::from(
            state.book_scope_by_name.get(&h.book_name) != Some(&super::WorldBookScope::Global),
        ) + 2 * usize::from(state.vector_hits.contains_key(&key));
        targets.push(Target {
            source: OfferSource::Catalog,
            key,
            unit_id: String::new(),
            rank,
        });
    }
    resolve_targets(service, state, query, targets).await
}

// Keep numeric references contiguous even when an optional row cannot fit. Only rows
// whose source is already grounded can be finished without first delivering a tool result.
pub(super) fn append_offers(
    prompt: &mut String,
    rows: usize,
    offered: &mut Vec<CandidateEval>,
    offers: &[(OfferSource, CandidateEval)],
    remaining: &mut usize,
) {
    for (source, cand) in offers {
        if offered.iter().any(|c| c.unit.unit_id == cand.unit.unit_id) {
            continue;
        }
        let label = match source {
            OfferSource::CurrentObject => "本轮对象",
            OfferSource::Assistant => "上轮提及，非既定事实",
            OfferSource::Carryover => "上轮在场，按当前场景重判",
            OfferSource::Catalog => "常驻目录，仅可先 read_unit_context",
        };
        let unit = &cand.unit;
        let title = truncate_to_token_budget(&collapse_whitespace(&unit.title), 22);
        let book = truncate_to_token_budget(&collapse_whitespace(&unit.book_name), 10);
        // The label must not turn a conditional skill into an unconditional instruction.
        let condition = if unit.unit_kind == UnitKind::SkillDirective {
            format!(
                "（启用：{}；退出：{}）",
                collapse_whitespace(&unit.activation_condition),
                collapse_whitespace(&unit.termination_condition)
            )
        } else {
            String::new()
        };
        let line = format!(
            "#{} {label}：{book} / {title}{condition}\n",
            rows + offered.len() + 1
        );
        let cost = estimate_tokens_fast(&line);
        if cost <= *remaining {
            *remaining -= cost;
            prompt.push_str(&line);
            offered.push(cand.clone());
        }
    }
}

const HEADER: &str =
    "候选补证（原文不代表触发。目录行首 #序号 也可直接选或补读；问分类时覆盖相关分项）：\n";

#[derive(Default)]
pub(super) struct CandidateEvidence {
    pub(super) text: String,
    pub(super) chapters: Vec<CandidateEval>,
}

pub(super) struct EvidenceBudget {
    pub(super) prompt_tokens: usize,
    pub(super) scan_tokens: usize,
}

/// Keep complete table rows together, but let continuous prose match beyond its opening.
fn matching_passages<'a>(
    body: &'a str,
    visible: &str,
    query: &QuerySignals,
    was_active: bool,
) -> Vec<(usize, &'a str)> {
    let mut matches = Vec::new();
    let mut best = None;
    let mut best_score = 0;
    for line in body.lines().map(str::trim) {
        if line.is_empty() {
            continue;
        }
        if line.starts_with('|') {
            // Rank complete mappings together, including the best hit from a source-index
            // excerpt. Suppressing that hit can leave only unrelated rows in the evidence.
            let terms = extract_meaningful_terms(line);
            let mut score = terms.intersection(&query.user_terms).count();
            if was_active {
                score += terms.intersection(&query.history_terms).count();
            }
            if score > 0 {
                matches.push((score, line));
            }
            continue;
        }
        if visible.contains(&line.to_lowercase()) {
            continue;
        }
        for sentence in line.split_inclusive(['。', '；', '！', '？', '!', '?']) {
            let score = extract_meaningful_terms(sentence)
                .intersection(&query.user_terms)
                .filter(|term| !visible.contains(term.as_str()))
                .count();
            if score > best_score {
                best_score = score;
                best = Some((score, sentence.trim()));
            }
        }
    }
    matches.extend(best);
    matches
}

fn eligible(cand: &CandidateEval, key: &EntryKey, state: &IndexedRetrievalState) -> bool {
    !cand.source_is_global_scope
        && !cand.is_quarantined_ambiguous()
        && !cand.entry.requires_runtime_eval
        && (cand.unit.unit_kind == UnitKind::EntityFacet || is_gameplay_mechanics_unit(&cand.unit))
        && (!cand.matched_current_user_keys.is_empty()
            || cand.has_reason(CandidateReason::LexicalFts)
            || cand.has_strong_specific_lexical_evidence)
        && is_agent_visible_sibling_unit(&cand.unit.unit_id, key, state)
        && !state.uncertain_dependency_hints.iter().any(|hint| {
            hint.edge.target_uid == key.1
                && hint.edge.target_book == key.0
                && hint.edge.has_activation_condition()
                && !state.closure_added_entries.contains(key)
        })
}

fn visible_chapter(
    unit: &CompiledUnit,
    key: &EntryKey,
    state: &IndexedRetrievalState,
    query: &QuerySignals,
) -> Option<CandidateEval> {
    if let Some(candidate) = state.candidates_by_id.get(&unit.unit_id) {
        return is_agent_visible_sibling_unit(&unit.unit_id, key, state).then(|| candidate.clone());
    }
    // A sibling outside the coarse pool must pass the same guards as a tool discovery.
    let rec = state.fg_entries.get(key)?;
    let header = state.header_by_key.get(key)?;
    let candidate = evaluate_router_lookup_unit_candidate(unit, rec, header, state, query);
    check_agent_candidate_admissible(&candidate, header, state).ok()
}

pub(super) async fn candidate_evidence(
    service: &WorldCompilerService,
    state: &IndexedRetrievalState,
    query: &QuerySignals,
    rows: &[CachedCandidateRow],
    scene_hints: &[usize],
    budget: EvidenceBudget,
    cache: &mut HashMap<EntryKey, WorldEntry>,
) -> Result<CandidateEvidence, ApplicationError> {
    let mut remaining = budget
        .prompt_tokens
        .saturating_sub(estimate_tokens_fast(HEADER));
    if remaining == 0 || query.user_terms.is_empty() {
        return Ok(CandidateEvidence::default());
    }
    let displayed: HashMap<_, _> = rows
        .iter()
        .enumerate()
        .map(|(idx, row)| (row.unit_id.as_str(), (idx + 1, row.render_key.is_some())))
        .collect();
    let mut seen = HashSet::new();
    let mut keys = BTreeSet::new();
    let mut scan_tokens = budget.scan_tokens;
    let mut spans = Vec::new();
    let mut lines = Vec::new();
    for (rank, cand) in state.candidate_slate.iter().enumerate() {
        let Some(&(number, true)) = displayed.get(cand.unit.unit_id.as_str()) else {
            continue;
        };
        let key = (cand.unit.book_name.clone(), cand.unit.uid);
        if !eligible(cand, &key, state) {
            continue;
        }
        // Only optional prefetch is metered here. Entries that do not fit remain selectable
        // and readable with the normal tools; count each source once across its spans.
        let cost = cand.entry_total_tokens.max(cand.unit.token_count);
        if (cost <= scan_tokens || keys.contains(&key))
            && (is_compressed_unit(&cand.unit)
                || (is_gameplay_mechanics_unit(&cand.unit)
                    && is_compressed_mechanics_unit(&cand.unit)))
        {
            if keys.insert(key.clone()) {
                scan_tokens -= cost;
            }
            spans.push((rank, number, cand, key.clone()));
        }
        if !seen.insert(key.clone()) || cand.unit.unit_kind != UnitKind::EntityFacet {
            continue;
        }
        // Defer candidate hydration and numbering until a complete, guarded row fits.
        let mut unique_titles = HashSet::new();
        let mut title_space = remaining;
        // Small corpora already have every scored sibling, but no coarse raw-unit index.
        let indexed = state.raw_units_by_entry.get(&key);
        let raw = indexed
            .into_iter()
            .flatten()
            .map(|&idx| &state.raw_fg_units[idx]);
        let scored = state
            .unit_ids_by_entry
            .get(&key)
            .filter(|_| indexed.is_none())
            .into_iter()
            .flatten()
            .filter_map(|id| state.candidates_by_id.get(id).map(|c| &c.unit));
        for unit in raw.chain(scored) {
            tokio::task::consume_budget().await;
            if unit.unit_kind != UnitKind::EntityFacet
                || unit.content_sha256 != cand.unit.content_sha256
                || displayed.contains_key(unit.unit_id.as_str())
                || is_unit_dynamic_for_observation(unit)
                || has_dynamic_ejs_logic(&unit.title)
            {
                continue;
            }
            if let Some((_, section)) = unit.title.rsplit_once(" · ")
                && unique_titles.insert(section)
            {
                let title = collapse_whitespace(section).replace('#', "＃");
                if !title.is_empty() {
                    let line = format!("目录（同 #{number}）：{title}\n");
                    let cost = estimate_tokens_fast(&line);
                    if cost > title_space {
                        continue;
                    }
                    title_space -= cost;
                    // Keep one source's categories together after each source's best passage.
                    lines.push((1, rank, line, Some(unit)));
                }
            }
        }
    }
    if !keys.is_empty() {
        let keys: Vec<_> = keys.into_iter().collect();
        for entry in service
            .world_info_repository()
            .get_entries_by_keys(&keys)
            .await?
        {
            tokio::task::yield_now().await;
            let key = (entry.book_name.clone(), entry.uid);
            if !entry.disabled
                && !has_dynamic_ejs_logic(&entry.content)
                && state
                    .fg_entries
                    .get(&key)
                    .is_some_and(|rec| is_valid_live_entry(&entry, &rec.content_sha256))
            {
                cache.insert(key, entry);
            }
        }
    }
    for (rank, number, cand, key) in spans {
        tokio::task::yield_now().await;
        let Some(body) = cache
            .get(&key)
            .and_then(|entry| cand.unit.source_span().extract_slice(&entry.content))
        else {
            continue;
        };
        let rendered = render_initial_candidate_title_and_summary(&cand.unit);
        let visible = format!("{} {}", rendered.title, rendered.summary).to_lowercase();
        let mut passages = matching_passages(body, &visible, query, scene_hints.contains(&number));
        passages.sort_by_key(|(score, _)| std::cmp::Reverse(*score));
        for (position, (_, text)) in passages.into_iter().enumerate() {
            lines.push((
                position,
                rank,
                format!("#{number} 原文：{}\n", collapse_whitespace(text)),
                None,
            ));
        }
    }
    // Give each source a chance before spending the rest on extra rows from one table.
    // Use this turn's retrieval rank, not its (possibly cache-reordered) display number.
    lines.sort_by_key(|(position, rank, ..)| (*position, *rank));
    let mut out = CandidateEvidence::default();
    for (_, _, mut line, chapter) in lines {
        if chapter.is_some() {
            let number = rows.len() + out.chapters.len() + 1;
            line = format!("#{number} {line}");
        }
        let cost = estimate_tokens_fast(&line);
        if cost > remaining {
            continue;
        }
        if let Some(unit) = chapter {
            tokio::task::consume_budget().await;
            let key = (unit.book_name.clone(), unit.uid);
            let Some(candidate) = visible_chapter(unit, &key, state, query) else {
                continue;
            };
            out.chapters.push(candidate);
        }
        if out.text.is_empty() {
            out.text.push_str(HEADER);
        }
        out.text.push_str(&line);
        remaining -= cost;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::matching_passages;
    use crate::services::world_compiler_service::planner::{
        PlannedWorldContextRequest, signals::build_query_signals,
    };

    #[test]
    fn partial_table_hits_keep_the_mapping_and_history_only_helps_a_continued_source() {
        let history = "| Q-40 | 西港水闸 | 操作员验印。 |";
        let current = "| Q-52 | 北岸渡场 | 船长与引航员共同签字。 |";
        let body = format!("{history}\n{current}\n| Q-53 | 南岸灯塔 | 值班员签字。 |");
        let query = build_query_signals(&PlannedWorldContextRequest {
            user_input: "继续核对北岸渡场。".to_string(),
            chat_history: vec![("user".to_string(), "查阅西港水闸。".to_string())],
            ..Default::default()
        });
        let matches = |active| {
            matching_passages(&body, &current.to_lowercase(), &query, active)
                .into_iter()
                .map(|(_, row)| row)
                .collect::<Vec<_>>()
        };
        assert_eq!(matches(false), [current]);
        assert_eq!(matches(true), [history, current]);
    }
}
