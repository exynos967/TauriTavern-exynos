//! Adaptive Multi-Step Read-Only Retrieval Agent for `WorldCompilerService`.
//!
//! Replaces single-pass LLM reconstruction with:
//! 1. A True Zero-Call Local Evidence Sufficiency Gate (`evaluate_local_sufficiency_gate`) that
//!    skips the LLM completely on routine, grounded, conflict-free turns (`0` calls, `0` tokens)
//!    while waking the Agent for Zero-Hit Semantic Rescue on non-trivial turns with empty local
//!    hits in a live corpus.
//! 2. A provider-agnostic structured JSON action protocol (`"action": "tool_call"` | `"finish"`)
//!    with multi-turn KV-cache prefix reuse (`CompilerLlmRequest.followup_messages`) keeping
//!    `system_prompt` and Step 1 `user_prompt` 100% byte-identical across Steps 1..N.
//! 3. Hard total-token (`agent_max_total_tokens`) and wall-clock (`agent_timeout_ms`) budgets,
//!    marginal-gain early convergence, 100% backward compatibility with legacy `"action"`-less
//!    Reconstructor JSON responses, and strict enforcement of every native activation,
//!    `ineligible_entries`, `AmbiguousKey` quarantine, and dynamic EJS safety invariant.

use std::collections::{HashMap, HashSet};
use std::time::Duration;

use serde::Deserialize;
use tokio::time::Instant;

use crate::errors::ApplicationError;
use tt_domain::models::world_info::compiler::{
    CompiledEntryRecord, CompiledUnit, KeyQuality, classify_key, has_dynamic_ejs_logic,
    is_generic_everyday_term, split_compound_world_key, strip_acu_meta_comment,
};
use tt_domain::models::world_info::distill::estimate_tokens_fast;
use tt_domain::models::world_info::{WorldBookScope, WorldEntry};
use tt_ports::repositories::world_info_repository::WorldEntryHeader;

use super::super::WorldCompilerService;
use super::super::extract_json_object_str;
use super::super::llm_client::{
    CompilerLlmRequest, CompilerLlmResponse, WorldCompilerLlmClient, sanitize_error_for_log,
    sanitize_text_for_log,
};
use super::admission::{
    DIAGNOSTIC_PREVIEW_MAX_CHARS, DYNAMIC_EJS_RUNTIME_MARKER, RECONSTRUCTOR_CORE_RULES,
    RECONSTRUCTOR_MAX_TOKENS, ReconstructionPlan, build_reconstructor_llm_request,
    build_reconstructor_user_prompt, is_candidate_admissible, is_compressed_mechanics_unit,
    is_compressed_unit, is_valid_live_entry, parse_reconstructor_plan, safe_response_preview,
};
use super::retrieval::{
    AgentHybridUnitHit, CandidateEval, CandidateReason, EntryKey, IndexedRetrievalState,
    ZERO_HIT_RESCUE_MIN_RAW_VECTOR_SCORE, apply_ambiguous_only_router_guard,
    evaluate_router_lookup_unit_candidate, header_looks_sensory, is_gameplay_mechanics_unit,
    is_js_regex_key, is_pinned_turn_contract, is_style_rule_unit, is_turn_contract_unit,
    search_hybrid_units_for_agent,
};
use super::signals::{
    ASCII_STOP_WORDS, CJK_STOP_NGRAMS, QuerySignals, collapse_whitespace,
    contains_any_boundary_cue, contains_cjk, is_cjk_char, is_verbatim_detail_question,
    split_cjk_content_chunks,
};
use super::{PlannedWorldContextRequest, WorldCompilerTurnTrace, is_valid_lookup_entry_record};

const MAX_AGENT_READ_UNITS_PER_STEP: usize = 4;
const MAX_AGENT_SEARCH_QUERIES_PER_STEP: usize = 4;
const MAX_AGENT_SEARCH_QUERY_CHARS: usize = 64;
const AGENT_SEARCH_PER_QUERY_LIMIT: usize = 8;
const MAX_AGENT_READ_CHARS_PER_UNIT: usize = 1_500;
const MAX_AGENT_COMPACT_FALLBACK_CHARS: usize = 400;
const MAX_AGENT_SIBLINGS_LISTED: usize = 12;
const MAX_AGENT_SEARCH_OBSERVATION_ROWS_PER_STEP: usize = 12;
const MAX_AGENT_TRANSCRIPT_CHARS: usize = 8_000;
const ZERO_HIT_RESCUE_MIN_CONTENT_CHARS: usize = 6;
const ZERO_HIT_RESCUE_SUBSTANTIVE_CONTENT_CHARS: usize = 14;
const ZERO_HIT_RESCUE_INQUIRY_CUES: &[&str] = &[
    "吗",
    "呢",
    "什么",
    "怎么",
    "如何",
    "为何",
    "为什么",
    "后果",
    "规则",
    "机制",
    "触发",
    "效果",
    "检定",
    "判定",
    "代价",
    "仪式",
    "禁忌",
    "传说",
    "秘密",
    "来历",
    "what",
    "how",
    "why",
    "rule",
    "effect",
    "trigger",
    "consequence",
    "check",
    "ritual",
    "secret",
];
const DEFAULT_AGENT_MAX_TOTAL_TOKENS: usize = 12_000;
const MIN_AGENT_MAX_TOTAL_TOKENS: usize = 2_000;
const MAX_AGENT_MAX_TOTAL_TOKENS: usize = 64_000;
const AGENT_MESSAGE_FRAMING_OVERHEAD_TOKENS: usize = 16;
const MIN_AGENT_COMPLETION_RESERVE: usize = 256;
const DEFAULT_AGENT_TIMEOUT_MS: u64 = 12_000;
const MIN_AGENT_TIMEOUT_MS: u64 = 2_000;
const MAX_AGENT_TIMEOUT_MS: u64 = 60_000;
const AGENT_FINISH_RESERVE_TOKENS: usize = 2_000;
const AGENT_FINISH_RESERVE_TIMEOUT_MS: u64 = 3_000;
const DYNAMIC_EJS_AGENT_PLACEHOLDER: &str = "[动态 EJS 模板：运行时按当前状态求值]";
const FINAL_STEP_USER_CUE: &str = "\n[FINAL STEP] 这是最后一步，必须输出 action: \"finish\" 并在对应槽位中提交所有需要注入的 unit_id（含工具新发现的 unit_id 及需要完整原文的 need_verbatim_spans），禁止再次 tool_call。";

/// Outcome of the True Zero-Call Local Evidence Sufficiency Gate before invoking the Agent LLM.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LocalSufficiencyDecision {
    /// Local candidates are clean, grounded, conflict-free, and complete -> skip LLM (`0` calls).
    Sufficient(&'static str),
    /// Zero non-pinned local hits on a non-trivial user turn in a corpus with live manifests ->
    /// wake the Agent so `search_units` can rescue implicit lore/rules.
    ZeroHitRescue,
    /// Multi-hop clues, ambiguity, compression, budget pressure, exclusivity conflicts, or
    /// ungrounded candidates require LLM Agent reasoning.
    InvokeAgent,
    /// No non-pinned candidates and semantic rescue is unwarranted (empty manifests or tiny input).
    SkipNoCandidates,
}

/// Evaluates whether Step 1's local evidence is already strictly sufficient (0 LLM calls) or
/// warrants waking the Adaptive Retrieval Agent (including Zero-Hit Semantic Rescue).
pub(super) fn evaluate_local_sufficiency_gate(
    req: &PlannedWorldContextRequest,
    state: &IndexedRetrievalState,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    query_signals: &QuerySignals,
    budget: usize,
    trace: &WorldCompilerTurnTrace,
) -> LocalSufficiencyDecision {
    let non_pinned: Vec<&CandidateEval> = state
        .candidate_slate
        .iter()
        .filter(|eval| {
            !is_pinned_turn_contract(
                &eval.unit,
                eval.source_constant,
                eval.entry_total_tokens,
                book_scope_by_name,
            )
        })
        .collect();

    // Case A — Zero-Hit Semantic Rescue.
    if non_pinned.is_empty() {
        if should_trigger_zero_hit_rescue(req, state, query_signals) {
            return LocalSufficiencyDecision::ZeroHitRescue;
        }
        return LocalSufficiencyDecision::SkipNoCandidates;
    }

    // Case B — Routine Clear Turn Zero-Call Fast Path.
    // 1. Compact Slate: <= 4 non-pinned units and <= 2 distinct (book_name, uid) entries.
    if non_pinned.len() > 4 {
        return LocalSufficiencyDecision::InvokeAgent;
    }
    let distinct_entries: HashSet<(&str, i64)> = non_pinned
        .iter()
        .map(|c| (c.unit.book_name.as_str(), c.unit.uid))
        .collect();
    if distinct_entries.len() > 2 {
        return LocalSufficiencyDecision::InvokeAgent;
    }

    // 2. Every candidate is strongly grounded in this turn and locally admissible
    //    (no ungrounded CONSTANT blue-light padding that needs LLM pruning).
    if non_pinned.iter().any(|cand| {
        !(cand.has_reason(CandidateReason::ExactKey)
            || cand.source_mandatory_active
            || cand.lexical_evidence >= 0.90)
            || is_candidate_admissible(cand, &state.focused_sensory_books).is_err()
    }) {
        return LocalSufficiencyDecision::InvokeAgent;
    }

    // 3. Zero Ambiguity / Quarantine.
    if !trace.ambiguous_quarantined_refs.is_empty()
        || non_pinned
            .iter()
            .any(|cand| !cand.matched_ambiguous_keys.is_empty() || cand.is_quarantined_ambiguous())
    {
        return LocalSufficiencyDecision::InvokeAgent;
    }

    // 4. Zero Exclusivity Conflicts across distinct entries in `non_pinned`.
    let mut group_to_entries = HashMap::<String, Vec<EntryKey>>::new();
    for cand in &non_pinned {
        let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
        if !cand.unit.exclusive_group.is_empty() {
            let entries = group_to_entries
                .entry(cand.unit.exclusive_group.clone())
                .or_default();
            if !entries.contains(&entry_key) {
                entries.push(entry_key.clone());
            }
        }
        if let Some(groups) = state.exclusivity_index.entry_groups.get(&entry_key) {
            for group in groups {
                let entries = group_to_entries.entry(group.clone()).or_default();
                if !entries.contains(&entry_key) {
                    entries.push(entry_key.clone());
                }
            }
        }
    }
    for (group, entries) in &group_to_entries {
        for (idx, a) in entries.iter().enumerate() {
            for b in &entries[idx + 1..] {
                if state.exclusivity_index.conflicts(group, a, b) {
                    return LocalSufficiencyDecision::InvokeAgent;
                }
            }
        }
    }

    // 5. Zero Compressed Units hiding potential multi-hop clues.
    if non_pinned.iter().any(|cand| {
        is_compressed_unit(&cand.unit)
            || ((is_gameplay_mechanics_unit(&cand.unit) || is_turn_contract_unit(&cand.unit))
                && is_compressed_mechanics_unit(&cand.unit))
    }) {
        return LocalSufficiencyDecision::InvokeAgent;
    }

    // 6. Zero Unresolved Cross-Reference / Dependency Clues (format-agnostic: explicit/quoted
    //    brackets, plain-text unloaded header/key references, and IR compiled_triples edges).
    if has_unresolved_cross_reference_clues(state) {
        return LocalSufficiencyDecision::InvokeAgent;
    }

    // 7. Zero Unfocused Sensory / Multi-Prose Synthesis / Verbatim Detail Question.
    let prose_style_count = non_pinned
        .iter()
        .filter(|cand| is_style_rule_unit(&cand.unit))
        .count();
    if non_pinned.iter().any(|cand| cand.is_sensory_skill())
        || prose_style_count >= 2
        || is_verbatim_detail_question(&query_signals.user_lower)
    {
        return LocalSufficiencyDecision::InvokeAgent;
    }

    // 8. Comfortably Within Budget across the full candidate slate.
    let total_slate_tokens: usize = state
        .candidate_slate
        .iter()
        .fold(0usize, |acc, c| acc.saturating_add(c.unit.token_count));
    if total_slate_tokens > budget {
        return LocalSufficiencyDecision::InvokeAgent;
    }

    LocalSufficiencyDecision::Sufficient("local_evidence_sufficient")
}

fn is_zero_hit_ignored_char(ch: char) -> bool {
    ch.is_whitespace()
        || ch.is_ascii_punctuation()
        || matches!(
            ch,
            '，' | '。'
                | '！'
                | '？'
                | '、'
                | '；'
                | '：'
                | '（'
                | '）'
                | '【'
                | '】'
                | '《'
                | '》'
                | '「'
                | '」'
                | '『'
                | '』'
                | '“'
                | '”'
                | '‘'
                | '’'
                | '—'
                | '…'
                | '·'
                | '～'
                | '｜'
                | '　'
        )
}

fn collect_sensory_manifest_books(state: &IndexedRetrievalState) -> HashSet<String> {
    state
        .manifests
        .iter()
        .filter(|m| m.book_role == "sensory_craft_pack")
        .map(|m| m.book_name.clone())
        .collect()
}

fn is_header_eligible_for_agent_discovery(
    header: &WorldEntryHeader,
    state: &IndexedRetrievalState,
    sensory_manifest_books: &HashSet<String>,
) -> bool {
    if header.disabled {
        return false;
    }
    if header_looks_sensory(header, sensory_manifest_books)
        && !state.focused_sensory_books.contains(&header.book_name)
    {
        return false;
    }
    let key = (header.book_name.clone(), header.uid);
    if state.ineligible_entries.contains(&key) {
        return false;
    }
    if !state.use_coarse_prefilter {
        let Some(rec) = state.fg_entries.get(&key) else {
            return false;
        };
        if !is_valid_lookup_entry_record(rec, header) {
            return false;
        }
    } else if let Some(rec) = state.fg_entries.get(&key)
        && !is_valid_lookup_entry_record(rec, header)
    {
        return false;
    }
    true
}

fn extract_zero_hit_user_signal_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::<String>::new();
    let mut seen = HashSet::<String>::new();
    let mut ascii_buf = String::new();
    let mut cjk_buf = Vec::<char>::new();

    let flush_ascii = |buf: &mut String, out: &mut Vec<String>, seen: &mut HashSet<String>| {
        if buf.len() >= 4 {
            let lower = buf.to_ascii_lowercase();
            if !lower.chars().all(|c| c.is_ascii_digit())
                && !ASCII_STOP_WORDS.contains(&lower.as_str())
                && !is_generic_everyday_term(&lower)
                && seen.insert(lower.clone())
            {
                out.push(lower);
            }
        }
        buf.clear();
    };

    let flush_cjk = |buf: &mut Vec<char>, out: &mut Vec<String>, seen: &mut HashSet<String>| {
        if buf.len() >= 2 {
            for chunk in split_cjk_content_chunks(buf) {
                if chunk.len() < 2 {
                    continue;
                }
                for window in chunk.windows(2) {
                    let gram: String = window.iter().collect();
                    if !CJK_STOP_NGRAMS.contains(&gram.as_str())
                        && !is_generic_everyday_term(&gram)
                        && seen.insert(gram.clone())
                    {
                        out.push(gram);
                    }
                }
            }
        }
        buf.clear();
    };

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() {
            flush_cjk(&mut cjk_buf, &mut out, &mut seen);
            ascii_buf.push(ch);
        } else if is_cjk_char(ch) {
            flush_ascii(&mut ascii_buf, &mut out, &mut seen);
            cjk_buf.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut out, &mut seen);
            flush_cjk(&mut cjk_buf, &mut out, &mut seen);
        }
    }
    flush_ascii(&mut ascii_buf, &mut out, &mut seen);
    flush_cjk(&mut cjk_buf, &mut out, &mut seen);

    out
}

fn should_trigger_zero_hit_rescue(
    req: &PlannedWorldContextRequest,
    state: &IndexedRetrievalState,
    query_signals: &QuerySignals,
) -> bool {
    if !req.adaptive_retrieval_agent_enabled || state.manifests.is_empty() {
        return false;
    }

    let sensory_manifest_books = collect_sensory_manifest_books(state);
    let eligible_headers: Vec<&WorldEntryHeader> = state
        .live_headers
        .iter()
        .filter(|h| is_header_eligible_for_agent_discovery(h, state, &sensory_manifest_books))
        .collect();
    if eligible_headers.is_empty() {
        return false;
    }

    // Pure dismissal turns leave `active_user_text` empty and should not trigger rescue.
    // Compute all length, inquiry, and lexical checks consistently on post-dismissal `active_text`.
    let active_text = if query_signals.active_user_text.trim().is_empty()
        && !query_signals.dismissed_clause_lower.is_empty()
    {
        return false;
    } else if query_signals.active_user_text.trim().is_empty() {
        req.user_input.as_str()
    } else {
        query_signals.active_user_text.as_str()
    };

    let content_chars = active_text
        .chars()
        .filter(|&ch| !is_zero_hit_ignored_char(ch))
        .count();
    if content_chars < ZERO_HIT_RESCUE_MIN_CONTENT_CHARS {
        return false;
    }

    let user_lower = active_text.to_lowercase();

    // 1. Explicit question or rule-inquiry intent.
    if active_text.contains('?')
        || active_text.contains('？')
        || contains_any_boundary_cue(&user_lower, ZERO_HIT_RESCUE_INQUIRY_CUES)
    {
        return true;
    }

    // 2. Substantive narrative / multi-clause input.
    if content_chars >= ZERO_HIT_RESCUE_SUBSTANTIVE_CONTENT_CHARS {
        return true;
    }

    // 3. Weak semantic (raw cosine >= 0.20) or lexical signal against eligible headers.
    if state.max_raw_vector_score.is_finite()
        && state.max_raw_vector_score >= ZERO_HIT_RESCUE_MIN_RAW_VECTOR_SCORE
    {
        return true;
    }

    let signal_tokens = extract_zero_hit_user_signal_tokens(active_text);
    if signal_tokens.is_empty() {
        return false;
    }

    for header in eligible_headers {
        let comment_lower = strip_acu_meta_comment(&header.comment).to_lowercase();
        if !comment_lower.is_empty()
            && signal_tokens
                .iter()
                .any(|tok| text_contains_dependency_term(&comment_lower, tok))
        {
            return true;
        }
        for raw_key in &header.keys {
            for part in split_compound_world_key(raw_key) {
                if is_js_regex_key(part) {
                    continue;
                }
                let key_lower = part.trim().to_lowercase();
                if !key_lower.is_empty()
                    && signal_tokens
                        .iter()
                        .any(|tok| text_contains_dependency_term(&key_lower, tok))
                {
                    return true;
                }
            }
        }
    }

    false
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CrossRefMarkerKind {
    /// Strong explicit cross-reference syntax (`【...】` or `[Cat]:Target`).
    Explicit,
    /// General quotation / bracket syntax (`《...》`, `「...」`, `『...』`, plain `[...]`),
    /// treated as an unresolved dependency when it matches an eligible unloaded entry so
    /// ordinary narrative quotation marks (e.g. `「琥珀信号灯」`) do not spuriously wake the Agent.
    Quoted,
}

struct UnloadedEligibleTargets {
    specific_terms: Vec<String>,
    specific_terms_set: HashSet<String>,
    header_haystacks: Vec<String>,
}

fn trim_dependency_term(raw: &str) -> &str {
    raw.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '【' | '】'
                    | '['
                    | ']'
                    | '《'
                    | '》'
                    | '「'
                    | '」'
                    | '『'
                    | '』'
                    | '('
                    | ')'
                    | '（'
                    | '）'
                    | '"'
                    | '\''
                    | '“'
                    | '”'
                    | '‘'
                    | '’'
                    | ':'
                    | '：'
                    | '|'
                    | '｜'
                    | '-'
                    | '—'
                    | '·'
                    | '，'
                    | ','
                    | '。'
                    | '；'
                    | ';'
                    | '、'
            )
    })
}

fn is_specific_dependency_term(raw: &str, state: &IndexedRetrievalState) -> bool {
    let trimmed = trim_dependency_term(raw);
    if trimmed.is_empty()
        || trimmed.contains("<%")
        || trimmed
            .chars()
            .any(|c| matches!(c, '\n' | '\r' | '｜' | '|' | '='))
        || trimmed.chars().all(|c| c.is_ascii_digit())
    {
        return false;
    }

    let cjk_count = trimmed.chars().filter(|&c| is_cjk_char(c)).count();
    let ascii_alnum_count = trimmed
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .count();
    if cjk_count < 2 && ascii_alnum_count < 4 {
        return false;
    }

    let term_lower = trimmed.to_lowercase();
    if state.total_fg_entries >= 6
        && state
            .corpus_df
            .get(&term_lower)
            .is_some_and(|&df| df.saturating_mul(10) >= state.total_fg_entries.saturating_mul(3))
    {
        return false;
    }

    let df = state.corpus_df.get(&term_lower).copied().unwrap_or(1);
    if classify_key(trimmed, df, state.total_fg_entries) != KeyQuality::Specific {
        return false;
    }
    if is_generic_everyday_term(trimmed)
        || CJK_STOP_NGRAMS.contains(&term_lower.as_str())
        || ASCII_STOP_WORDS.contains(&term_lower.as_str())
    {
        return false;
    }

    true
}

fn text_contains_dependency_term(haystack_lower: &str, term_lower: &str) -> bool {
    if term_lower.is_empty() || haystack_lower.is_empty() {
        return false;
    }
    if contains_cjk(term_lower) {
        return haystack_lower.contains(term_lower);
    }

    let mut offset = 0usize;
    while let Some(rel) = haystack_lower[offset..].find(term_lower) {
        let start = offset + rel;
        let end = start + term_lower.len();
        let left_ok = haystack_lower[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        let right_ok = haystack_lower[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        if left_ok && right_ok {
            return true;
        }
        let step = haystack_lower[start..]
            .chars()
            .next()
            .map_or(1, char::len_utf8);
        offset = start + step;
    }
    false
}

fn collect_unloaded_eligible_targets(state: &IndexedRetrievalState) -> UnloadedEligibleTargets {
    let loaded_entry_keys: HashSet<(&str, i64)> = state
        .candidate_slate
        .iter()
        .map(|c| (c.unit.book_name.as_str(), c.unit.uid))
        .collect();
    let sensory_manifest_books = collect_sensory_manifest_books(state);

    let mut specific_terms = Vec::<String>::new();
    let mut specific_terms_set = HashSet::<String>::new();
    let mut header_haystacks = Vec::<String>::new();
    let mut seen_haystacks = HashSet::<String>::new();

    let mut push_specific = |raw: &str| {
        let trimmed = trim_dependency_term(raw);
        if is_specific_dependency_term(trimmed, state) {
            let lower = trimmed.to_lowercase();
            if specific_terms_set.insert(lower.clone()) {
                specific_terms.push(lower);
            }
        }
    };
    let mut push_haystack = |raw: &str| {
        let lower = raw.trim().to_lowercase();
        if !lower.is_empty() && seen_haystacks.insert(lower.clone()) {
            header_haystacks.push(lower);
        }
    };

    for header in &state.live_headers {
        if loaded_entry_keys.contains(&(header.book_name.as_str(), header.uid)) {
            continue;
        }
        if !is_header_eligible_for_agent_discovery(header, state, &sensory_manifest_books) {
            continue;
        }

        let stripped_comment = strip_acu_meta_comment(&header.comment);
        let trimmed_comment = trim_dependency_term(&stripped_comment);
        if !trimmed_comment.is_empty() && !trimmed_comment.contains("<%") {
            push_haystack(trimmed_comment);
            push_specific(trimmed_comment);
            if let Some(split_idx) = trimmed_comment.find(['｜', '|', '（', '(', '：', ':']) {
                let head = trim_dependency_term(&trimmed_comment[..split_idx]);
                push_specific(head);
            }
        }

        for raw_key in &header.keys {
            for part in split_compound_world_key(raw_key) {
                if is_js_regex_key(part) {
                    continue;
                }
                let trimmed_key = trim_dependency_term(part);
                if !trimmed_key.is_empty() {
                    push_haystack(trimmed_key);
                    push_specific(trimmed_key);
                }
            }
        }
    }

    UnloadedEligibleTargets {
        specific_terms,
        specific_terms_set,
        header_haystacks,
    }
}

fn matches_unloaded_target(target_lower: &str, unloaded: &UnloadedEligibleTargets) -> bool {
    if unloaded.specific_terms_set.contains(target_lower) {
        return true;
    }
    if unloaded
        .header_haystacks
        .iter()
        .any(|hay| text_contains_dependency_term(hay, target_lower))
    {
        return true;
    }
    unloaded
        .specific_terms
        .iter()
        .any(|unloaded_term| text_contains_dependency_term(target_lower, unloaded_term))
}

fn has_unresolved_cross_reference_clues(state: &IndexedRetrievalState) -> bool {
    let unloaded = collect_unloaded_eligible_targets(state);

    for source_cand in &state.candidate_slate {
        // 1. Explicit & broadened bracket/quote cross-reference clues.
        let mut refs = extract_bracketed_cross_references_typed(&source_cand.unit.compact_text);
        refs.extend(extract_bracketed_cross_references_typed(
            &source_cand.unit.title,
        ));

        for (term, kind) in refs {
            let term_lower = term.to_lowercase();
            if is_cross_ref_term_covered(&term_lower, source_cand, state) {
                continue;
            }
            match kind {
                CrossRefMarkerKind::Explicit => return true,
                CrossRefMarkerKind::Quoted => {
                    if is_specific_dependency_term(&term, state)
                        && matches_unloaded_target(&term_lower, &unloaded)
                    {
                        return true;
                    }
                }
            }
        }

        // 2. Plain-text unloaded header/key dependency scan (works with zero brackets).
        if !unloaded.specific_terms.is_empty() {
            let compact_lower = source_cand.unit.compact_text.to_lowercase();
            let title_lower = source_cand.unit.title.to_lowercase();
            for term_lower in &unloaded.specific_terms {
                if (text_contains_dependency_term(&compact_lower, term_lower)
                    || text_contains_dependency_term(&title_lower, term_lower))
                    && !is_cross_ref_term_covered(term_lower, source_cand, state)
                {
                    return true;
                }
            }
        }

        // 3. IR `compiled_triples` outgoing edge check against eligible unloaded entries.
        if !unloaded.header_haystacks.is_empty() {
            let entry_key = (source_cand.unit.book_name.clone(), source_cand.unit.uid);
            if let Some(outgoing_targets) = state.outgoing_triple_targets_by_entry.get(&entry_key) {
                for raw_target in outgoing_targets {
                    let trimmed = trim_dependency_term(raw_target);
                    if !is_specific_dependency_term(trimmed, state) {
                        continue;
                    }
                    let target_lower = trimmed.to_lowercase();
                    if matches_unloaded_target(&target_lower, &unloaded)
                        && !is_cross_ref_term_covered(&target_lower, source_cand, state)
                    {
                        return true;
                    }
                }
            }
        }
    }
    false
}

fn is_heading_delimiter_char(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            ':' | '：'
                | '-'
                | '—'
                | '–'
                | '|'
                | '｜'
                | '/'
                | '·'
                | '（'
                | '('
                | '）'
                | ')'
                | '【'
                | '】'
                | '['
                | ']'
                | '《'
                | '》'
                | '「'
                | '」'
                | '『'
                | '』'
        )
}

fn strip_heading_cross_ref_tail(text_lower: &str) -> &str {
    let mut cutoff = text_lower.len();
    for marker in [
        "（", "(", "参见", "详见", "见【", "见[", "见《", "见「", "见『", "见 ", "见：", "见:",
        "触发",
    ] {
        if let Some(pos) = text_lower.find(marker) {
            cutoff = cutoff.min(pos);
        }
    }
    &text_lower[..cutoff]
}

fn is_wrapped_non_leading_ref(heading_prefix: &str, clean_term: &str) -> bool {
    for (open, close) in [
        ('【', '】'),
        ('[', ']'),
        ('《', '》'),
        ('「', '」'),
        ('『', '』'),
    ] {
        let wrapped = format!("{open}{clean_term}{close}");
        if let Some(wrapped_pos) = heading_prefix.find(&wrapped)
            && !heading_prefix[..wrapped_pos].trim().is_empty()
        {
            return true;
        }
    }
    false
}

fn is_self_heading_match(text_lower: &str, term_lower: &str) -> bool {
    let clean_term = term_lower.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '【' | '】' | '[' | ']' | '《' | '》' | '「' | '」' | '『' | '』'
            )
    });
    if clean_term.is_empty() {
        return false;
    }

    let heading_prefix = strip_heading_cross_ref_tail(text_lower);
    if is_wrapped_non_leading_ref(heading_prefix, clean_term) {
        return false;
    }

    let clean_prefix = heading_prefix.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '【' | '】' | '[' | ']' | '《' | '》' | '「' | '」' | '『' | '』'
            )
    });
    if clean_prefix.is_empty() {
        return false;
    }
    if clean_prefix == clean_term {
        return true;
    }
    clean_prefix
        .strip_prefix(clean_term)
        .is_some_and(|rest| rest.chars().next().is_some_and(is_heading_delimiter_char))
}

fn is_loaded_heading_identity_match(text_lower: &str, term_lower: &str) -> bool {
    if is_self_heading_match(text_lower, term_lower) {
        return true;
    }
    let clean_term = trim_dependency_term(term_lower);
    if clean_term.is_empty() {
        return false;
    }
    let heading_prefix = strip_heading_cross_ref_tail(text_lower);
    if is_wrapped_non_leading_ref(heading_prefix, clean_term) {
        return false;
    }
    heading_prefix
        .split([':', '：', '|', '｜', '/', '·', '-', '—', '–'])
        .any(|seg| trim_dependency_term(seg) == clean_term)
}

fn is_cross_ref_term_covered(
    term_lower: &str,
    source_cand: &CandidateEval,
    state: &IndexedRetrievalState,
) -> bool {
    let clean_term = trim_dependency_term(term_lower);
    if clean_term.is_empty() {
        return false;
    }
    for cand in &state.candidate_slate {
        let is_same_entry = cand.unit.book_name == source_cand.unit.book_name
            && cand.unit.uid == source_cand.unit.uid;

        let title_lower = cand.unit.title.to_lowercase();
        let title_covers = if is_same_entry {
            is_self_heading_match(&title_lower, clean_term)
        } else {
            is_loaded_heading_identity_match(&title_lower, clean_term)
        };
        if title_covers {
            return true;
        }

        let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
        if let Some(header) = state.header_by_key.get(&entry_key) {
            let comment_lower = strip_acu_meta_comment(&header.comment).to_lowercase();
            let comment_covers = if is_same_entry {
                is_self_heading_match(&comment_lower, clean_term)
            } else {
                is_loaded_heading_identity_match(&comment_lower, clean_term)
            };
            if comment_covers {
                return true;
            }
            if header
                .keys
                .iter()
                .flat_map(|k| split_compound_world_key(k))
                .any(|k| {
                    if is_js_regex_key(k) {
                        return false;
                    }
                    let kl = trim_dependency_term(k).to_lowercase();
                    !kl.is_empty() && kl == clean_term
                })
            {
                return true;
            }
        }
    }
    false
}

#[cfg_attr(not(test), allow(dead_code))]
fn extract_bracketed_cross_references(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::<String>::new();
    for (term, _) in extract_bracketed_cross_references_typed(text) {
        if seen.insert(term.to_lowercase()) {
            out.push(term);
        }
    }
    out
}

fn extract_bracketed_cross_references_typed(text: &str) -> Vec<(String, CrossRefMarkerKind)> {
    const OPEN_DELIMS: [char; 5] = ['【', '[', '《', '「', '『'];
    let mut out = Vec::new();
    let mut seen = HashSet::<(String, bool)>::new();
    let mut cursor = 0usize;

    let mut push_ref = |term: &str, kind: CrossRefMarkerKind| {
        if is_valid_cross_ref_term(term)
            && seen.insert((term.to_lowercase(), kind == CrossRefMarkerKind::Explicit))
        {
            out.push((term.to_string(), kind));
        }
    };

    while let Some(open_rel) = text[cursor..].find(OPEN_DELIMS) {
        let open_pos = cursor + open_rel;
        let Some(open_ch) = text[open_pos..].chars().next() else {
            break;
        };
        let close_ch = match open_ch {
            '【' => '】',
            '[' => ']',
            '《' => '》',
            '「' => '」',
            '『' => '』',
            _ => break,
        };
        let after_open = open_pos + open_ch.len_utf8();
        let Some(close_rel) = text[after_open..].find(close_ch) else {
            cursor = after_open;
            continue;
        };

        let inner_raw = &text[after_open..after_open + close_rel];
        let after_close = after_open + close_rel + close_ch.len_utf8();
        if inner_raw.contains(['\n', '\r', '【', '[', '《', '「', '『']) {
            cursor = after_open;
            continue;
        }

        let inner = inner_raw.trim();
        match open_ch {
            '【' => {
                push_ref(inner, CrossRefMarkerKind::Explicit);
            }
            '[' => {
                let rest_after_close = text[after_close..].trim_start_matches([' ', '\t']);
                let colon_tail = rest_after_close
                    .strip_prefix(':')
                    .or_else(|| rest_after_close.strip_prefix('：'));
                if let Some(after_colon) = colon_tail {
                    let cat_chars = inner.chars().count();
                    if (1..=10).contains(&cat_chars) && !inner.chars().any(char::is_whitespace) {
                        let target_start = after_colon.trim_start_matches([' ', '\t']);
                        let target_end = target_start
                            .find(|c: char| {
                                matches!(
                                    c,
                                    '\n' | '\r'
                                        | ' '
                                        | '\t'
                                        | '，'
                                        | ','
                                        | '。'
                                        | '；'
                                        | ';'
                                        | '、'
                                        | '·'
                                        | '|'
                                        | '/'
                                        | '('
                                        | '（'
                                        | ')'
                                        | '）'
                                        | '['
                                        | ']'
                                        | '【'
                                        | '】'
                                        | '《'
                                        | '》'
                                        | '「'
                                        | '」'
                                        | '『'
                                        | '』'
                                        | '！'
                                        | '!'
                                        | '？'
                                        | '?'
                                )
                            })
                            .unwrap_or(target_start.len());
                        let target = target_start[..target_end].trim();
                        push_ref(target, CrossRefMarkerKind::Explicit);
                    }
                    // Also retain `[Target]: description` as a soft quoted candidate if `inner`
                    // itself matches an eligible unloaded entry.
                    push_ref(inner, CrossRefMarkerKind::Quoted);
                } else {
                    push_ref(inner, CrossRefMarkerKind::Quoted);
                }
            }
            '《' | '「' | '『' => {
                push_ref(inner, CrossRefMarkerKind::Quoted);
            }
            _ => {}
        }

        cursor = after_close;
    }

    out
}

fn is_valid_cross_ref_term(term: &str) -> bool {
    let char_count = term.chars().count();
    (2..=16).contains(&char_count)
        && !term.chars().any(|c| {
            matches!(
                c,
                '\n' | '\r' | '｜' | '|' | '=' | ':' | '：' | '/' | ';' | '；' | ',' | '，'
            )
        })
        && term
            .chars()
            .any(|c| c.is_alphabetic() || matches!(c as u32, 0x3400..=0x9FFF | 0xF900..=0xFAFF))
}

#[derive(Debug, Deserialize)]
struct AgentStepEnvelope {
    #[serde(default)]
    action: Option<String>,
    #[serde(default)]
    search_units: Option<Vec<String>>,
    #[serde(default)]
    read_unit_context: Option<Vec<String>>,
    #[serde(default)]
    rejected_false_positives: Option<Vec<serde_json::Value>>,
    #[serde(default)]
    selected_world_facts: Option<Vec<String>>,
    #[serde(default)]
    selected_characters: Option<Vec<String>>,
    #[serde(default)]
    selected_skills: Option<Vec<String>>,
    #[serde(default)]
    selected_references: Option<Vec<String>>,
    #[serde(default)]
    need_verbatim_spans: Option<Vec<String>>,
    #[serde(default)]
    lookup_queries: Option<Vec<String>>,
    #[serde(default)]
    synthesized_craft_and_rules: Option<String>,
}

#[derive(Debug)]
enum ParsedAgentAction {
    ToolCall {
        search_units: Vec<String>,
        read_unit_context: Vec<String>,
        has_selection_fields: bool,
    },
    Finish,
}

const ZERO_HIT_CATALOG_HEADER: &str =
    "CATALOG (L0 条目标题目录，可结合用户意图挑词传给 search_units):\n";
const MAX_ZERO_HIT_CATALOG_CANDIDATES: usize = 120;
const MAX_ZERO_HIT_CATALOG_TITLES: usize = 60;
const MAX_ZERO_HIT_SINGLE_TITLE_CHARS: usize = 48;
const MAX_ZERO_HIT_BOOK_NAME_CHARS: usize = 64;
const MAX_ZERO_HIT_CATALOG_CHARS: usize = 1_200;

/// Builds a compact progressive-disclosure L0 title catalog from live headers with strict
/// fail-closed positive authorization across both small and large corpora (zero entry body reads;
/// on `use_coarse_prefilter`, batch-fetches only lightweight `CompiledEntryRecord` metadata for up
/// to 120 candidate headers and excludes any header missing a valid foreground record) and a hard
/// total character cap (`<= MAX_ZERO_HIT_CATALOG_CHARS`) covering header, book prefixes, and the
/// first title.
async fn build_zero_hit_rescue_catalog(
    service: &WorldCompilerService,
    state: &IndexedRetrievalState,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    diagnostics: &mut Vec<String>,
) -> String {
    let unfocused_sensory_books: HashSet<&str> = state
        .manifests
        .iter()
        .filter(|m| {
            m.book_role == "sensory_craft_pack"
                && !state.focused_sensory_books.contains(&m.book_name)
        })
        .map(|m| m.book_name.as_str())
        .collect();

    let mut candidate_headers: Vec<&WorldEntryHeader> = state
        .live_headers
        .iter()
        .filter(|h| {
            if h.disabled || unfocused_sensory_books.contains(h.book_name.as_str()) {
                return false;
            }
            let key = (h.book_name.clone(), h.uid);
            if state.ineligible_entries.contains(&key) {
                return false;
            }
            if !state.use_coarse_prefilter {
                let Some(rec) = state.fg_entries.get(&key) else {
                    return false;
                };
                if !is_valid_lookup_entry_record(rec, h) {
                    return false;
                }
            } else if let Some(rec) = state.fg_entries.get(&key)
                && !is_valid_lookup_entry_record(rec, h)
            {
                return false;
            }
            let title = h.comment.trim();
            !title.is_empty() && !title.contains("<%")
        })
        .collect();
    if candidate_headers.is_empty() {
        return String::new();
    }

    candidate_headers.sort_by(|a, b| {
        let scope_rank = |book: &str| match book_scope_by_name.get(book) {
            Some(WorldBookScope::Chat) => 0u8,
            Some(WorldBookScope::Character | WorldBookScope::Persona) => 1u8,
            Some(WorldBookScope::Global) | None => 2u8,
        };
        scope_rank(&a.book_name)
            .cmp(&scope_rank(&b.book_name))
            .then_with(|| a.book_name.cmp(&b.book_name))
            .then_with(|| a.uid.cmp(&b.uid))
    });
    candidate_headers.truncate(MAX_ZERO_HIT_CATALOG_CANDIDATES);

    let mut fetched_records = HashMap::<EntryKey, CompiledEntryRecord>::new();
    if state.use_coarse_prefilter {
        let mut seen_missing = HashSet::<EntryKey>::new();
        let mut missing_keys = Vec::<EntryKey>::new();
        for header in &candidate_headers {
            let key = (header.book_name.clone(), header.uid);
            if !state.fg_entries.contains_key(&key) && seen_missing.insert(key.clone()) {
                missing_keys.push(key);
            }
        }
        if !missing_keys.is_empty() {
            match service
                .world_compiler_repository()
                .list_compiled_entries_for_keys(&missing_keys)
                .await
            {
                Ok(records) => {
                    for rec in records {
                        fetched_records.insert((rec.book_name.clone(), rec.uid), rec);
                    }
                }
                Err(err) => {
                    let safe_err = sanitize_error_for_log(&ApplicationError::from(err));
                    diagnostics.push(format!(
                        "planner zero_hit_catalog_metadata_error: {safe_err}"
                    ));
                }
            }
        }
    }

    let header_chars = ZERO_HIT_CATALOG_HEADER.chars().count();
    let mut current_out_chars = header_chars;
    let mut grouped = Vec::<(String, String, Vec<String>)>::new();
    let mut total_titles = 0usize;

    for header in candidate_headers {
        if total_titles >= MAX_ZERO_HIT_CATALOG_TITLES
            || current_out_chars >= MAX_ZERO_HIT_CATALOG_CHARS
        {
            break;
        }
        let key = (header.book_name.clone(), header.uid);
        let Some(rec) = state
            .fg_entries
            .get(&key)
            .or_else(|| fetched_records.get(&key))
        else {
            continue;
        };
        if !is_valid_lookup_entry_record(rec, header) {
            continue;
        }

        let collapsed_title = collapse_whitespace(&header.comment);
        if collapsed_title.is_empty() {
            continue;
        }
        let clean_title = clip_chars(&collapsed_title, MAX_ZERO_HIT_SINGLE_TITLE_CHARS);
        let title_chars = clean_title.chars().count();

        if let Some((last_book, _, titles)) = grouped.last_mut()
            && last_book == &header.book_name
        {
            if titles.contains(&clean_title) {
                continue;
            }
            // Appending `" | "` (3 chars) + `clean_title` onto the existing book line.
            let entry_overhead = 3usize.saturating_add(title_chars);
            if current_out_chars.saturating_add(entry_overhead) > MAX_ZERO_HIT_CATALOG_CHARS {
                break;
            }
            current_out_chars = current_out_chars.saturating_add(entry_overhead);
            total_titles += 1;
            titles.push(clean_title);
        } else {
            let clean_book = clip_chars(
                &collapse_whitespace(&header.book_name),
                MAX_ZERO_HIT_BOOK_NAME_CHARS,
            );
            // New line: `"- ["` (3) + `clean_book` + `"] "` (2) + `clean_title` + `"\n"` (1).
            let entry_overhead = 6usize
                .saturating_add(clean_book.chars().count())
                .saturating_add(title_chars);
            if current_out_chars.saturating_add(entry_overhead) > MAX_ZERO_HIT_CATALOG_CHARS {
                break;
            }
            current_out_chars = current_out_chars.saturating_add(entry_overhead);
            total_titles += 1;
            grouped.push((header.book_name.clone(), clean_book, vec![clean_title]));
        }
    }

    if grouped.is_empty() {
        return String::new();
    }

    let mut out = String::from(ZERO_HIT_CATALOG_HEADER);
    for (_, clean_book, titles) in grouped {
        out.push_str("- [");
        out.push_str(&clean_book);
        out.push_str("] ");
        out.push_str(&titles.join(" | "));
        out.push('\n');
    }
    debug_assert!(
        out.chars().count() <= MAX_ZERO_HIT_CATALOG_CHARS,
        "zero-hit catalog exceeded hard char cap: {} > {}",
        out.chars().count(),
        MAX_ZERO_HIT_CATALOG_CHARS
    );
    out
}

fn estimate_followup_messages_tokens(messages: &[(String, String)]) -> usize {
    let mut total = 0usize;
    for (_, content) in messages {
        total = total
            .saturating_add(estimate_tokens_fast(content))
            .saturating_add(AGENT_MESSAGE_FRAMING_OVERHEAD_TOKENS);
    }
    total
}

fn estimate_agent_request_input_tokens(
    system_prompt: &str,
    user_prompt: &str,
    followup_messages: &[(String, String)],
) -> usize {
    estimate_tokens_fast(system_prompt)
        .saturating_add(AGENT_MESSAGE_FRAMING_OVERHEAD_TOKENS)
        .saturating_add(estimate_tokens_fast(user_prompt))
        .saturating_add(AGENT_MESSAGE_FRAMING_OVERHEAD_TOKENS)
        .saturating_add(estimate_followup_messages_tokens(followup_messages))
}

/// Resolves the defensively clamped end-to-end wall-clock timeout budget for the Retrieval Agent
/// (shared across Step 2 LLM turns, L0 catalog metadata checks, read-only tools, and any final
/// Finish `lookup_queries` 1-hop lookup).
pub(super) fn resolve_agent_timeout_budget(req: &PlannedWorldContextRequest) -> Duration {
    Duration::from_millis(if req.agent_timeout_ms == 0 {
        DEFAULT_AGENT_TIMEOUT_MS
    } else {
        req.agent_timeout_ms
            .clamp(MIN_AGENT_TIMEOUT_MS, MAX_AGENT_TIMEOUT_MS)
    })
}

fn account_agent_llm_usage(
    resp: &CompilerLlmResponse,
    est_input: usize,
    step: usize,
    max_steps: usize,
    max_total_tokens: usize,
    trace: &mut WorldCompilerTurnTrace,
) -> (usize, usize, usize) {
    let effective_prompt = if resp.prompt_tokens > 0 {
        resp.prompt_tokens
    } else {
        est_input
    };
    let effective_completion = if resp.completion_tokens > 0 {
        resp.completion_tokens
    } else if !resp.text.trim().is_empty() {
        estimate_tokens_fast(&resp.text).max(1)
    } else {
        0
    };

    trace.reconstructor_prompt_tokens = trace
        .reconstructor_prompt_tokens
        .saturating_add(effective_prompt);
    trace.reconstructor_completion_tokens = trace
        .reconstructor_completion_tokens
        .saturating_add(effective_completion);

    let consumed_tokens = trace
        .reconstructor_prompt_tokens
        .saturating_add(trace.reconstructor_completion_tokens);
    if consumed_tokens > max_total_tokens {
        trace.agent_budget_capped = true;
        trace.diagnostics.push(format!(
            "planner agent_token_budget_exceeded (step={step}/{max_steps}, consumed={consumed_tokens}, budget={max_total_tokens})"
        ));
    }

    (effective_prompt, effective_completion, consumed_tokens)
}

/// Normalizes a hybrid FTS + unit-vector score into the planner's bounded `[1.15, 2.8]` band.
pub(super) fn normalize_agent_hit_score(hit: &AgentHybridUnitHit) -> f32 {
    let raw = if hit.score.is_finite() && hit.score > 0.0 {
        hit.score
    } else {
        0.0
    };
    let base = if hit.via_fts && hit.via_vector {
        1.55
    } else if hit.via_fts {
        1.25
    } else {
        1.15
    };
    (base + (raw.clamp(0.0, 4.0) * 0.35).min(1.25)).min(2.8)
}

/// Executes Step 2 Planned Reconstruction via either the legacy 1-pass Reconstructor (when the
/// adaptive agent is disabled or `agent_max_steps <= 1`) or the bounded multi-step read-only
/// Retrieval Agent (`max_steps` clamped to `1..=4`, default `3`), preserving a 100% byte-identical
/// `[system_prompt, user_prompt]` KV-cache prefix across Steps 1..N and enforcing hard total-token
/// and wall-clock timeout budgets.
///
/// Returns `None` on any LLM error, budget/timeout cap, invalid JSON, refusal, or unrecovered
/// final-step non-finish so the caller falls back cleanly to
/// `plan_deterministically(&state.candidate_slate, ...)`.
#[allow(clippy::too_many_arguments)]
pub(super) async fn run_adaptive_retrieval_agent(
    service: &WorldCompilerService,
    req: &PlannedWorldContextRequest,
    client: &dyn WorldCompilerLlmClient,
    state: &mut IndexedRetrievalState,
    book_names: &[String],
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    query_signals: &QuerySignals,
    deadline: Instant,
    trace: &mut WorldCompilerTurnTrace,
) -> Option<ReconstructionPlan> {
    let max_steps = req.agent_max_steps.clamp(1, 4);
    let max_total_tokens = if req.agent_max_total_tokens == 0 {
        DEFAULT_AGENT_MAX_TOTAL_TOKENS
    } else {
        req.agent_max_total_tokens
            .clamp(MIN_AGENT_MAX_TOTAL_TOKENS, MAX_AGENT_MAX_TOTAL_TOKENS)
    };
    let timeout_budget = resolve_agent_timeout_budget(req);

    // 1-pass Reconstructor path: exact original prompt & parser, enforced under the same hard
    // pre-send cumulative token budget and end-to-end wall-clock deadline.
    if !req.adaptive_retrieval_agent_enabled || max_steps <= 1 {
        if Instant::now() >= deadline {
            trace.agent_budget_capped = true;
            trace.agent_skip_reason = Some("agent_timeout".to_string());
            trace.diagnostics.push(format!(
                "planner agent_timeout (step=1/1, budget_ms={}); fell back to local planner",
                timeout_budget.as_millis()
            ));
            return None;
        }
        let mut llm_req = build_reconstructor_llm_request(
            req,
            &state.manifests,
            &state.candidate_slate,
            book_scope_by_name,
        );
        let consumed_tokens = trace
            .reconstructor_prompt_tokens
            .saturating_add(trace.reconstructor_completion_tokens);
        let est_input = estimate_agent_request_input_tokens(
            &llm_req.system_prompt,
            &llm_req.user_prompt,
            &llm_req.followup_messages,
        );
        let remaining = max_total_tokens.saturating_sub(consumed_tokens);
        if remaining < est_input.saturating_add(MIN_AGENT_COMPLETION_RESERVE) {
            trace.agent_budget_capped = true;
            trace.agent_skip_reason = Some("agent_token_budget_exhausted".to_string());
            trace.diagnostics.push(format!(
                "planner agent_token_budget_exhausted (step=1/1, consumed={consumed_tokens}, est_input={est_input}, budget={max_total_tokens}); fell back to local planner"
            ));
            return None;
        }
        llm_req.max_tokens = llm_req
            .max_tokens
            .min((remaining - est_input).min(u32::MAX as usize) as u32);
        trace.agent_steps_used = trace.agent_steps_used.saturating_add(1);
        return match tokio::time::timeout_at(deadline, client.complete(llm_req)).await {
            Ok(Ok(resp)) => {
                let (_, effective_completion, _) =
                    account_agent_llm_usage(&resp, est_input, 1, 1, max_total_tokens, trace);
                parse_reconstructor_plan(
                    &resp.text,
                    effective_completion,
                    &state.candidate_slate,
                    &mut trace.diagnostics,
                )
            }
            Ok(Err(err)) => {
                let safe_err = sanitize_error_for_log(&err);
                trace.diagnostics.push(format!(
                    "planner llm_reconstructor_error: {safe_err}; fell back to local planner"
                ));
                None
            }
            Err(_) => {
                trace.agent_budget_capped = true;
                trace.agent_skip_reason = Some("agent_timeout".to_string());
                trace.diagnostics.push(format!(
                    "planner agent_timeout (step=1/1, budget_ms={}); fell back to local planner",
                    timeout_budget.as_millis()
                ));
                None
            }
        };
    }

    // Adaptive Multi-Step Read-Only Retrieval Agent loop with KV-cache prefix reuse:
    // `system_prompt` and `base_user_prompt` are built ONCE and kept 100% byte-identical across
    // Steps 1..N; only `followup_messages` grows append-only with `(assistant, user)` deltas.
    let system_prompt = build_agent_system_prompt(max_steps);
    let mut base_user_prompt = build_reconstructor_user_prompt(
        req,
        &state.manifests,
        &state.candidate_slate,
        book_scope_by_name,
    );
    if trace.agent_zero_hit_rescue {
        match tokio::time::timeout_at(
            deadline,
            build_zero_hit_rescue_catalog(
                service,
                state,
                book_scope_by_name,
                &mut trace.diagnostics,
            ),
        )
        .await
        {
            Ok(catalog) => {
                if !catalog.is_empty() {
                    base_user_prompt.push_str(&catalog);
                }
            }
            Err(_) => {
                trace.agent_budget_capped = true;
                trace.agent_skip_reason = Some("agent_timeout".to_string());
                trace.diagnostics.push(format!(
                    "planner agent_tool_timeout (step=0/{max_steps}, budget_ms={}); fell back to local planner",
                    timeout_budget.as_millis()
                ));
                return None;
            }
        }
    }
    let mut followup_messages = Vec::<(String, String)>::new();
    let mut followup_chars = 0usize;
    let mut loaded_entries_cache = HashMap::<EntryKey, WorldEntry>::new();
    let mut siblings_loaded_entries = HashSet::<EntryKey>::new();
    let mut already_read_units = HashSet::<String>::new();
    let mut already_searched_queries = HashSet::<String>::new();
    let mut force_finish_next = false;
    // Track the exact provider-reported (or conservative) prompt token count of the byte-stable
    // prefix sent on the previous step so multi-turn pre-send admission never underestimates the
    // unchanged prefix below the provider's observed billing floor (Codex vNext.9 R2 P2-01).
    let mut prev_step_prompt_tokens = 0usize;
    let mut prev_followup_len = 0usize;

    for step in 1..=max_steps {
        if Instant::now() >= deadline {
            trace.agent_budget_capped = true;
            trace.agent_skip_reason = Some("agent_timeout".to_string());
            trace.diagnostics.push(format!(
                "planner agent_timeout (step={step}/{max_steps}, budget_ms={}); fell back to local planner",
                timeout_budget.as_millis()
            ));
            return None;
        }

        let consumed_tokens = trace
            .reconstructor_prompt_tokens
            .saturating_add(trace.reconstructor_completion_tokens);
        let raw_est_input = estimate_agent_request_input_tokens(
            &system_prompt,
            &base_user_prompt,
            &followup_messages,
        );
        let observed_prefix_floor = if prev_step_prompt_tokens > 0 {
            let delta_est =
                estimate_followup_messages_tokens(&followup_messages[prev_followup_len..]);
            prev_step_prompt_tokens.saturating_add(delta_est)
        } else {
            0
        };
        let est_input = raw_est_input.max(observed_prefix_floor);
        let remaining = max_total_tokens.saturating_sub(consumed_tokens);
        if remaining < est_input.saturating_add(MIN_AGENT_COMPLETION_RESERVE) {
            trace.agent_budget_capped = true;
            trace.agent_skip_reason = Some("agent_token_budget_exhausted".to_string());
            trace.diagnostics.push(format!(
                "planner agent_token_budget_exhausted (step={step}/{max_steps}, consumed={consumed_tokens}, est_input={est_input}, budget={max_total_tokens}); fell back to local planner"
            ));
            return None;
        }
        let step_max_tokens =
            RECONSTRUCTOR_MAX_TOKENS.min((remaining - est_input).min(u32::MAX as usize) as u32);

        let is_final_step = step == max_steps || force_finish_next;
        let llm_req = CompilerLlmRequest {
            system_prompt: system_prompt.clone(),
            user_prompt: base_user_prompt.clone(),
            followup_messages: followup_messages.clone(),
            max_tokens: step_max_tokens,
            temperature: 0.0,
            json_mode: true,
        };
        trace.agent_steps_used = trace.agent_steps_used.saturating_add(1);

        let resp = match tokio::time::timeout_at(deadline, client.complete(llm_req)).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(err)) => {
                let safe_err = sanitize_error_for_log(&err);
                trace.diagnostics.push(format!(
                    "planner agent_llm_error (step={step}/{max_steps}): {safe_err}; fell back to local planner"
                ));
                return None;
            }
            Err(_) => {
                trace.agent_budget_capped = true;
                trace.agent_skip_reason = Some("agent_timeout".to_string());
                trace.diagnostics.push(format!(
                    "planner agent_timeout (step={step}/{max_steps}, budget_ms={}); fell back to local planner",
                    timeout_budget.as_millis()
                ));
                return None;
            }
        };

        let (effective_prompt, effective_completion, consumed_tokens) =
            account_agent_llm_usage(&resp, est_input, step, max_steps, max_total_tokens, trace);
        prev_step_prompt_tokens = effective_prompt;
        prev_followup_len = followup_messages.len();

        let action = match parse_agent_action(&resp.text, &mut trace.diagnostics) {
            Ok(action) => action,
            Err(reason) => {
                let preview = safe_response_preview(&resp.text, DIAGNOSTIC_PREVIEW_MAX_CHARS);
                trace.diagnostics.push(format!(
                    "planner agent_parse_error (step={step}/{max_steps}, completion_tokens={effective_completion}): {reason}; preview=\"{preview}\""
                ));
                return None;
            }
        };

        match action {
            ParsedAgentAction::Finish => {
                return parse_reconstructor_plan(
                    &resp.text,
                    effective_completion,
                    &state.candidate_slate,
                    &mut trace.diagnostics,
                );
            }
            ParsedAgentAction::ToolCall {
                search_units,
                read_unit_context,
                has_selection_fields,
            } => {
                if is_final_step {
                    if has_selection_fields {
                        trace.diagnostics.push(format!(
                            "planner agent_final_step_coerced_to_finish (step={step}/{max_steps})"
                        ));
                        return parse_reconstructor_plan(
                            &resp.text,
                            effective_completion,
                            &state.candidate_slate,
                            &mut trace.diagnostics,
                        );
                    }
                    if !search_units.is_empty()
                        && tokio::time::timeout_at(
                            deadline,
                            execute_agent_search_units(
                                service,
                                req,
                                &search_units,
                                book_names,
                                book_scope_by_name,
                                state,
                                query_signals,
                                &mut already_searched_queries,
                                trace,
                            ),
                        )
                        .await
                        .is_err()
                    {
                        trace.agent_budget_capped = true;
                        trace.agent_skip_reason = Some("agent_timeout".to_string());
                        trace.diagnostics.push(format!(
                            "planner agent_tool_timeout (step={step}/{max_steps}, budget_ms={}); fell back to local planner",
                            timeout_budget.as_millis()
                        ));
                        return None;
                    }
                    trace.diagnostics.push(format!(
                        "planner agent_final_step_tool_call_fallback (step={step}/{max_steps}); fell back to local planner"
                    ));
                    return None;
                }

                if search_units.is_empty() && read_unit_context.is_empty() {
                    if has_selection_fields {
                        return parse_reconstructor_plan(
                            &resp.text,
                            effective_completion,
                            &state.candidate_slate,
                            &mut trace.diagnostics,
                        );
                    }
                    if consumed_tokens >= max_total_tokens {
                        trace.agent_budget_capped = true;
                        trace.agent_skip_reason = Some("agent_token_budget_exhausted".to_string());
                        trace.diagnostics.push(format!(
                            "planner agent_token_budget_exhausted (step={step}/{max_steps}, consumed={consumed_tokens}, budget={max_total_tokens}); fell back to local planner"
                        ));
                        return None;
                    }
                    trace.diagnostics.push(format!(
                        "planner agent_empty_tool_call (step={step}/{max_steps}): advancing directly to final finish step"
                    ));
                    force_finish_next = true;
                    let assistant_echo = serde_json::json!({
                        "action": "tool_call",
                        "search_units": [],
                        "read_unit_context": [],
                    })
                    .to_string();
                    let mut user_followup = format!(
                        "STEP {step} TOOL_RESULT: 无有效工具参数，请直接收敛提交最终计划。\n"
                    );
                    user_followup.push_str(FINAL_STEP_USER_CUE);
                    followup_messages.push(("assistant".to_string(), assistant_echo));
                    followup_messages.push(("user".to_string(), user_followup));
                    continue;
                }

                if consumed_tokens >= max_total_tokens {
                    if !search_units.is_empty()
                        && tokio::time::timeout_at(
                            deadline,
                            execute_agent_search_units(
                                service,
                                req,
                                &search_units,
                                book_names,
                                book_scope_by_name,
                                state,
                                query_signals,
                                &mut already_searched_queries,
                                trace,
                            ),
                        )
                        .await
                        .is_err()
                    {
                        trace.agent_budget_capped = true;
                        trace.agent_skip_reason = Some("agent_timeout".to_string());
                        trace.diagnostics.push(format!(
                            "planner agent_tool_timeout (step={step}/{max_steps}, budget_ms={}); fell back to local planner",
                            timeout_budget.as_millis()
                        ));
                        return None;
                    }
                    trace.agent_budget_capped = true;
                    trace.agent_skip_reason = Some("agent_token_budget_exhausted".to_string());
                    trace.diagnostics.push(format!(
                        "planner agent_token_budget_exhausted (step={step}/{max_steps}, consumed={consumed_tokens}, budget={max_total_tokens}); fell back to local planner"
                    ));
                    return None;
                }

                let mut step_obs = format!("STEP {step} TOOL_OBSERVATIONS:\n");
                let mut total_new_info = 0usize;

                if !read_unit_context.is_empty() {
                    let Ok((read_obs, new_reads)) = tokio::time::timeout_at(
                        deadline,
                        execute_agent_read_unit_context(
                            service,
                            req,
                            &read_unit_context,
                            state,
                            query_signals,
                            &mut loaded_entries_cache,
                            &mut siblings_loaded_entries,
                            &mut already_read_units,
                            trace,
                        ),
                    )
                    .await
                    else {
                        trace.agent_budget_capped = true;
                        trace.agent_skip_reason = Some("agent_timeout".to_string());
                        trace.diagnostics.push(format!(
                            "planner agent_tool_timeout (step={step}/{max_steps}, budget_ms={}); fell back to local planner",
                            timeout_budget.as_millis()
                        ));
                        return None;
                    };
                    total_new_info = total_new_info.saturating_add(new_reads);
                    if !read_obs.is_empty() {
                        step_obs.push_str(&read_obs);
                    }
                }

                if !search_units.is_empty() {
                    let Ok((search_obs, new_discoveries)) = tokio::time::timeout_at(
                        deadline,
                        execute_agent_search_units(
                            service,
                            req,
                            &search_units,
                            book_names,
                            book_scope_by_name,
                            state,
                            query_signals,
                            &mut already_searched_queries,
                            trace,
                        ),
                    )
                    .await
                    else {
                        trace.agent_budget_capped = true;
                        trace.agent_skip_reason = Some("agent_timeout".to_string());
                        trace.diagnostics.push(format!(
                            "planner agent_tool_timeout (step={step}/{max_steps}, budget_ms={}); fell back to local planner",
                            timeout_budget.as_millis()
                        ));
                        return None;
                    };
                    total_new_info = total_new_info.saturating_add(new_discoveries);
                    if !search_obs.is_empty() {
                        step_obs.push_str(&search_obs);
                    }
                }

                if total_new_info == 0 {
                    step_obs.push_str(
                        "NOTE: 本步只读工具未发现更多新信息，请直接输出最终 finish 计划。\n",
                    );
                    force_finish_next = true;
                }

                let next_step = step + 1;
                let updated_consumed_tokens = trace
                    .reconstructor_prompt_tokens
                    .saturating_add(trace.reconstructor_completion_tokens);
                let remaining_tokens = max_total_tokens.saturating_sub(updated_consumed_tokens);
                let remaining_time = deadline.saturating_duration_since(Instant::now());
                let finish_reserve_timeout =
                    Duration::from_millis(AGENT_FINISH_RESERVE_TIMEOUT_MS).min(timeout_budget / 2);
                let est_next_input_floor = est_input
                    .max(prev_step_prompt_tokens)
                    .saturating_add(estimate_tokens_fast(&step_obs))
                    .saturating_add(AGENT_MESSAGE_FRAMING_OVERHEAD_TOKENS.saturating_mul(2))
                    .saturating_add(estimate_tokens_fast(FINAL_STEP_USER_CUE));
                let finish_reserve_tokens = AGENT_FINISH_RESERVE_TOKENS.max(
                    est_next_input_floor
                        .saturating_add(MIN_AGENT_COMPLETION_RESERVE)
                        .saturating_add(512),
                );
                if remaining_tokens < finish_reserve_tokens
                    || remaining_time < finish_reserve_timeout
                {
                    if next_step < max_steps && !force_finish_next {
                        trace.agent_budget_capped = true;
                        trace.diagnostics.push(format!(
                            "planner agent_budget_early_converge (after_step={step}/{max_steps}, remaining_tokens={remaining_tokens}, remaining_ms={})",
                            remaining_time.as_millis()
                        ));
                    }
                    force_finish_next = true;
                }

                let remaining_obs_chars = MAX_AGENT_TRANSCRIPT_CHARS.saturating_sub(followup_chars);
                let mut user_followup = if remaining_obs_chars == 0 {
                    format!(
                        "STEP {step} TOOL_OBSERVATIONS: (观测长度已达上限，请直接基于已有信息收敛)\n"
                    )
                } else {
                    let clipped = clip_chars(&step_obs, remaining_obs_chars);
                    followup_chars = followup_chars.saturating_add(clipped.chars().count());
                    clipped
                };

                if next_step == max_steps || force_finish_next {
                    user_followup.push_str(FINAL_STEP_USER_CUE);
                }

                let assistant_echo = serde_json::json!({
                    "action": "tool_call",
                    "search_units": search_units,
                    "read_unit_context": read_unit_context,
                })
                .to_string();
                followup_messages.push(("assistant".to_string(), assistant_echo));
                followup_messages.push(("user".to_string(), user_followup));
            }
        }
    }

    None
}

fn build_agent_system_prompt(max_steps: usize) -> String {
    format!(
        concat!(
            "你是 WorldCompiler 的 Adaptive Planned Reconstructor（自适应多步只读检索与场景规划重构器）。",
            "你的职责是在把世界书注入写作模型之前做精准筛选、去噪、按需只读探索与回源。\n",
            "严格仅输出单个紧凑合法 JSON 对象（禁止任何额外说明文字）。\n",
            "【自适应行动协议（最多 {max_steps} 步）】\n",
            "- 如果当前 CANDIDATES 已覆盖本回合所需事实/角色/规则，请直接输出 `action: \"finish\"`（1步结束，零额外开销）。\n",
            "- 当 CANDIDATES (0) 且 USER 问题隐含需要世界书设定/规则时，可输出 `action: \"tool_call\"` 使用 `search_units` 根据 BOOKS 摘要补查相关条目；若本回合确实无需任何世界书，则直接输出空槽位的 `action: \"finish\"`。\n",
            "- 仅当候选条目指向了缺失的下游实体/仪式/血脉/技能/判定规则（多跳因果链），或需要阅读某候选的原文正文才能确定下一跳要搜什么时，输出 `action: \"tool_call\"`，可调用只读工具 `search_units`（最多4条查询词，联合 FTS + 向量检索）与/或 `read_unit_context`（最多4个 `unit_id`，返回原文片段与同条目兄弟单元列表）。\n",
            "- 当收到 `[FINAL STEP]` 提示时，必须直接输出 `action: \"finish\"`，禁止再次 `tool_call`。\n",
            "- Option A（只读工具调用）JSON Schema:\n",
            "{{\"action\":\"tool_call\",\"search_units\":[\"query 1\",\"query 2\"],\"read_unit_context\":[\"unit_id_1\",\"unit_id_2\"]}}\n",
            "- Option B（完成并提交计划）JSON Schema:\n",
            "{{\"action\":\"finish\",\"rejected_false_positives\":[\"unit_id\"],",
            "\"selected_world_facts\":[\"...\"],\"selected_characters\":[\"...\"],",
            "\"selected_skills\":[\"...\"],\"selected_references\":[\"...\"],",
            "\"need_verbatim_spans\":[\"...\"],\"lookup_queries\":[],\"synthesized_craft_and_rules\":null}}\n",
            "【筛选与分槽规则（输出 action: \"finish\" 时严格遵循）】\n",
            "{rules}"
        ),
        max_steps = max_steps,
        rules = RECONSTRUCTOR_CORE_RULES,
    )
}

fn parse_agent_action(
    raw_text: &str,
    diagnostics: &mut Vec<String>,
) -> Result<ParsedAgentAction, String> {
    let json_str =
        extract_json_object_str(raw_text).ok_or_else(|| "missing JSON object".to_string())?;
    let envelope: AgentStepEnvelope = serde_json::from_str(json_str)
        .map_err(|err| format!("invalid JSON: {}", sanitize_text_for_log(&err.to_string())))?;

    let search_units = sanitize_agent_queries(envelope.search_units.unwrap_or_default());
    let read_unit_context = sanitize_agent_read_ids(envelope.read_unit_context.unwrap_or_default());
    let has_selection_fields = !envelope
        .selected_world_facts
        .as_deref()
        .unwrap_or(&[])
        .is_empty()
        || !envelope
            .selected_characters
            .as_deref()
            .unwrap_or(&[])
            .is_empty()
        || !envelope
            .selected_skills
            .as_deref()
            .unwrap_or(&[])
            .is_empty()
        || !envelope
            .selected_references
            .as_deref()
            .unwrap_or(&[])
            .is_empty()
        || !envelope
            .need_verbatim_spans
            .as_deref()
            .unwrap_or(&[])
            .is_empty()
        || !envelope.lookup_queries.as_deref().unwrap_or(&[]).is_empty()
        || !envelope
            .rejected_false_positives
            .as_deref()
            .unwrap_or(&[])
            .is_empty()
        || envelope
            .synthesized_craft_and_rules
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty());

    let action_norm = envelope
        .action
        .as_deref()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();

    match action_norm.as_str() {
        "finish" => Ok(ParsedAgentAction::Finish),
        "" => {
            // Strict backward compatibility: omitted/empty `"action"` parses as `"finish"`
            // whenever selection fields are present (or both tool arrays are empty).
            if (!search_units.is_empty() || !read_unit_context.is_empty()) && !has_selection_fields
            {
                Ok(ParsedAgentAction::ToolCall {
                    search_units,
                    read_unit_context,
                    has_selection_fields,
                })
            } else {
                Ok(ParsedAgentAction::Finish)
            }
        }
        "tool_call" => Ok(ParsedAgentAction::ToolCall {
            search_units,
            read_unit_context,
            has_selection_fields,
        }),
        other => {
            if has_selection_fields {
                diagnostics.push(format!(
                    "planner agent_unknown_action_coerced_finish: action=\"{}\"",
                    sanitize_text_for_log(other)
                ));
                Ok(ParsedAgentAction::Finish)
            } else {
                Err(format!(
                    "unsupported action \"{}\"",
                    sanitize_text_for_log(other)
                ))
            }
        }
    }
}

fn sanitize_agent_queries(raw_queries: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::<String>::new();
    for raw in raw_queries {
        let trimmed = raw.trim();
        let clipped: String = trimmed.chars().take(MAX_AGENT_SEARCH_QUERY_CHARS).collect();
        let normalized = clipped.trim();
        if normalized.chars().count() < 2 {
            continue;
        }
        if seen.insert(normalized.to_lowercase()) {
            out.push(normalized.to_string());
            if out.len() >= MAX_AGENT_SEARCH_QUERIES_PER_STEP {
                break;
            }
        }
    }
    out
}

fn sanitize_agent_read_ids(raw_ids: Vec<String>) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::<String>::new();
    for raw in raw_ids {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
            if out.len() >= MAX_AGENT_READ_UNITS_PER_STEP {
                break;
            }
        }
    }
    out
}

fn check_agent_candidate_admissible(
    cand: &CandidateEval,
    header: &WorldEntryHeader,
    state: &IndexedRetrievalState,
) -> Result<CandidateEval, &'static str> {
    let mut guarded = cand.clone();
    apply_ambiguous_only_router_guard(&mut guarded, header, state);
    is_candidate_admissible(&guarded, &state.focused_sensory_books).map_err(|(_, tag)| tag)?;
    Ok(guarded)
}

fn is_agent_visible_sibling_unit(
    sib_id: &str,
    expected_entry_key: &EntryKey,
    state: &IndexedRetrievalState,
) -> bool {
    let Some(sib_cand) = state.candidates_by_id.get(sib_id) else {
        return false;
    };
    let entry_key = (sib_cand.unit.book_name.clone(), sib_cand.unit.uid);
    if &entry_key != expected_entry_key || state.ineligible_entries.contains(&entry_key) {
        return false;
    }
    let Some(header) = state.header_by_key.get(&entry_key) else {
        return false;
    };
    let Some(entry_rec) = state.fg_entries.get(&entry_key) else {
        return false;
    };
    if !is_valid_lookup_entry_record(entry_rec, header)
        || sib_cand.unit.content_sha256 != entry_rec.content_sha256
    {
        return false;
    }
    check_agent_candidate_admissible(sib_cand, header, state).is_ok()
}

#[allow(clippy::too_many_arguments)]
async fn execute_agent_read_unit_context(
    service: &WorldCompilerService,
    req: &PlannedWorldContextRequest,
    requested_unit_ids: &[String],
    state: &mut IndexedRetrievalState,
    query_signals: &QuerySignals,
    loaded_entries_cache: &mut HashMap<EntryKey, WorldEntry>,
    siblings_loaded_entries: &mut HashSet<EntryKey>,
    already_read_units: &mut HashSet<String>,
    trace: &mut WorldCompilerTurnTrace,
) -> (String, usize) {
    trace.agent_tool_calls = trace.agent_tool_calls.saturating_add(1);

    let mut validated_units = Vec::<(String, EntryKey)>::new();
    let mut keys_to_fetch = Vec::<EntryKey>::new();
    let mut seen_fetch_keys = HashSet::<EntryKey>::new();
    let mut sibling_fetch_keys = Vec::<EntryKey>::new();

    for unit_id in requested_unit_ids
        .iter()
        .take(MAX_AGENT_READ_UNITS_PER_STEP)
    {
        if already_read_units.contains(unit_id) {
            continue;
        }
        let Some(cand) = state.candidates_by_id.get(unit_id) else {
            trace.diagnostics.push(format!(
                "planner agent_read_unknown_unit_blocked: {}",
                sanitize_text_for_log(unit_id)
            ));
            continue;
        };
        let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
        if state.ineligible_entries.contains(&entry_key) {
            trace.diagnostics.push(format!(
                "planner agent_read_ineligible_blocked: {}",
                sanitize_text_for_log(unit_id)
            ));
            continue;
        }
        let Some(header) = state.header_by_key.get(&entry_key) else {
            trace.diagnostics.push(format!(
                "planner agent_read_missing_header_blocked: {}",
                sanitize_text_for_log(unit_id)
            ));
            continue;
        };
        let Some(entry_rec) = state.fg_entries.get(&entry_key) else {
            trace.diagnostics.push(format!(
                "planner agent_read_missing_ir_blocked: {}",
                sanitize_text_for_log(unit_id)
            ));
            continue;
        };
        if !is_valid_lookup_entry_record(entry_rec, header)
            || cand.unit.content_sha256 != entry_rec.content_sha256
        {
            trace.diagnostics.push(format!(
                "planner agent_read_invalid_record_blocked: {}",
                sanitize_text_for_log(unit_id)
            ));
            continue;
        }
        if let Err(diag_tag) = check_agent_candidate_admissible(cand, header, state) {
            trace.diagnostics.push(format!(
                "agent read_unit_context inadmissible_blocked: {} ({diag_tag})",
                sanitize_text_for_log(unit_id)
            ));
            continue;
        }

        if !loaded_entries_cache.contains_key(&entry_key)
            && seen_fetch_keys.insert(entry_key.clone())
        {
            keys_to_fetch.push(entry_key.clone());
        }
        if siblings_loaded_entries.insert(entry_key.clone()) {
            sibling_fetch_keys.push(entry_key.clone());
        }
        validated_units.push((unit_id.clone(), entry_key));
    }

    if validated_units.is_empty() {
        return (String::new(), 0);
    }

    if !keys_to_fetch.is_empty() {
        match service
            .world_info_repository()
            .get_entries_by_keys(&keys_to_fetch)
            .await
        {
            Ok(entries) => {
                for entry in entries {
                    loaded_entries_cache.insert((entry.book_name.clone(), entry.uid), entry);
                }
            }
            Err(err) => {
                let safe_err = sanitize_error_for_log(&ApplicationError::from(err));
                trace
                    .diagnostics
                    .push(format!("planner agent_read_entries_error: {safe_err}"));
            }
        }
    }

    // Hydrate unloaded sibling units so multi-unit entries reveal their full table of contents
    // (and admissible siblings become selectable/readable on subsequent steps).
    if !sibling_fetch_keys.is_empty() {
        match service
            .world_compiler_repository()
            .list_compiled_units_for_entries(&sibling_fetch_keys)
            .await
        {
            Ok(sibling_units) => {
                let mut valid_siblings = Vec::<CompiledUnit>::new();
                for sib in sibling_units {
                    let entry_key = (sib.book_name.clone(), sib.uid);
                    if state.ineligible_entries.contains(&entry_key) {
                        continue;
                    }
                    let Some(header) = state.header_by_key.get(&entry_key) else {
                        continue;
                    };
                    let Some(entry_rec) = state.fg_entries.get(&entry_key) else {
                        continue;
                    };
                    if !is_valid_lookup_entry_record(entry_rec, header)
                        || sib.content_sha256 != entry_rec.content_sha256
                    {
                        continue;
                    }
                    valid_siblings.push(sib);
                }

                if !valid_siblings.is_empty() {
                    state
                        .exclusivity_index
                        .ingest_units(&valid_siblings, &state.header_by_key);
                }

                for sib in valid_siblings {
                    let entry_key = (sib.book_name.clone(), sib.uid);
                    let sib_id = sib.unit_id.clone();
                    if state.candidates_by_id.contains_key(&sib_id) {
                        if is_agent_visible_sibling_unit(&sib_id, &entry_key, state) {
                            let entry_units = state.unit_ids_by_entry.entry(entry_key).or_default();
                            if !entry_units.contains(&sib_id) {
                                entry_units.push(sib_id);
                                let cands = &state.candidates_by_id;
                                entry_units.sort_by(|a, b| {
                                    let a_start =
                                        cands.get(a).map_or(usize::MAX, |c| c.unit.byte_start);
                                    let b_start =
                                        cands.get(b).map_or(usize::MAX, |c| c.unit.byte_start);
                                    a_start.cmp(&b_start).then_with(|| a.cmp(b))
                                });
                            }
                        }
                        continue;
                    }

                    let Some(header) = state.header_by_key.get(&entry_key).cloned() else {
                        continue;
                    };
                    let Some(entry_rec) = state.fg_entries.get(&entry_key).cloned() else {
                        continue;
                    };
                    let sib_eval = evaluate_router_lookup_unit_candidate(
                        &sib,
                        &entry_rec,
                        &header,
                        state,
                        query_signals,
                    );
                    if let Ok(guarded_sib) =
                        check_agent_candidate_admissible(&sib_eval, &header, state)
                        && register_unit_in_state(state, guarded_sib, true)
                    {
                        trace.agent_units_discovered =
                            trace.agent_units_discovered.saturating_add(1);
                    }
                }
            }
            Err(err) => {
                let safe_err = sanitize_error_for_log(&ApplicationError::from(err));
                trace
                    .diagnostics
                    .push(format!("planner agent_read_siblings_error: {safe_err}"));
            }
        }
    }

    let mut obs = String::new();
    let mut new_reads = 0usize;

    for (unit_id, entry_key) in validated_units {
        let Some(cand) = state.candidates_by_id.get(&unit_id) else {
            continue;
        };
        let Some(entry) = loaded_entries_cache.get(&entry_key) else {
            trace.diagnostics.push(format!(
                "planner agent_read_missing_raw_entry: {}",
                sanitize_text_for_log(&unit_id)
            ));
            continue;
        };
        if !is_valid_live_entry(entry, &cand.unit.content_sha256) {
            trace.diagnostics.push(format!(
                "planner agent_read_hash_mismatch_rejected: {}",
                sanitize_text_for_log(&unit_id)
            ));
            continue;
        }

        let is_dynamic = has_dynamic_ejs_logic(&entry.content)
            || cand.entry.requires_runtime_eval
            || cand.unit.requires_runtime_eval
            || cand.unit.compact_text.contains(DYNAMIC_EJS_RUNTIME_MARKER);

        let body_text = if is_dynamic {
            if let Some(pre_eval) = req
                .pre_evaluated_entries
                .get(&entry_key)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty() && !has_dynamic_ejs_logic(s))
            {
                clip_chars(pre_eval, MAX_AGENT_READ_CHARS_PER_UNIT)
            } else {
                let compact_stripped = cand
                    .unit
                    .compact_text
                    .replace(DYNAMIC_EJS_RUNTIME_MARKER, "");
                let safe_compact = if has_dynamic_ejs_logic(&compact_stripped) {
                    String::new()
                } else {
                    clip_chars(
                        &collapse_whitespace(&compact_stripped),
                        MAX_AGENT_COMPACT_FALLBACK_CHARS,
                    )
                };
                if safe_compact.is_empty() {
                    DYNAMIC_EJS_AGENT_PLACEHOLDER.to_string()
                } else {
                    format!("{DYNAMIC_EJS_AGENT_PLACEHOLDER} {safe_compact}")
                }
            }
        } else {
            let raw_slice = cand
                .unit
                .source_span()
                .extract_slice(&entry.content)
                .map(str::trim)
                .filter(|s| !s.is_empty() && !has_dynamic_ejs_logic(s))
                .unwrap_or_else(|| {
                    if has_dynamic_ejs_logic(&cand.unit.compact_text) {
                        ""
                    } else {
                        cand.unit.compact_text.trim()
                    }
                });
            clip_chars(raw_slice, MAX_AGENT_READ_CHARS_PER_UNIT)
        };

        let siblings_line = state
            .unit_ids_by_entry
            .get(&entry_key)
            .map(|sibs| {
                sibs.iter()
                    .filter(|sib_id| {
                        *sib_id != &unit_id
                            && is_agent_visible_sibling_unit(sib_id, &entry_key, state)
                    })
                    .filter_map(|sib_id| {
                        let sib_cand = state.candidates_by_id.get(sib_id)?;
                        Some(format!(
                            "{} ({})",
                            sib_id,
                            clip_chars(&collapse_whitespace(&sib_cand.unit.title), 36)
                        ))
                    })
                    .take(MAX_AGENT_SIBLINGS_LISTED)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default();

        obs.push_str(&format!(
            "READ_UNIT {} ({} | {}):\n{}\n",
            unit_id,
            collapse_whitespace(&cand.unit.book_name),
            clip_chars(&collapse_whitespace(&cand.unit.title), 48),
            body_text
        ));
        if !siblings_line.is_empty() {
            obs.push_str(&format!("SIBLINGS: {siblings_line}\n"));
        }

        already_read_units.insert(unit_id);
        new_reads += 1;
    }

    (obs, new_reads)
}

#[allow(clippy::too_many_arguments)]
async fn execute_agent_search_units(
    service: &WorldCompilerService,
    req: &PlannedWorldContextRequest,
    queries: &[String],
    book_names: &[String],
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    state: &mut IndexedRetrievalState,
    query_signals: &QuerySignals,
    already_searched_queries: &mut HashSet<String>,
    trace: &mut WorldCompilerTurnTrace,
) -> (String, usize) {
    trace.agent_tool_calls = trace.agent_tool_calls.saturating_add(1);

    let fresh_queries: Vec<String> = queries
        .iter()
        .take(MAX_AGENT_SEARCH_QUERIES_PER_STEP)
        .filter(|q| already_searched_queries.insert(q.to_lowercase()))
        .cloned()
        .collect();
    if fresh_queries.is_empty() {
        return (String::new(), 0);
    }

    let raw_hits = search_hybrid_units_for_agent(
        service,
        &fresh_queries,
        book_names,
        book_scope_by_name,
        state,
        req.local_embedding_model,
        req.vector_top_k,
        req.vector_min_score,
        AGENT_SEARCH_PER_QUERY_LIMIT,
        &mut trace.diagnostics,
    )
    .await;

    let mut candidate_hits = Vec::<AgentHybridUnitHit>::new();
    let mut seen_hit_ids = HashSet::<String>::new();
    let mut missing_entry_keys = Vec::<EntryKey>::new();
    let mut seen_missing_keys = HashSet::<EntryKey>::new();

    for hit in raw_hits {
        let unit = &hit.unit;
        if !book_scope_by_name.contains_key(&unit.book_name)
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
        match service
            .world_compiler_repository()
            .list_compiled_entries_for_keys(&missing_entry_keys)
            .await
        {
            Ok(fetched_entries) => {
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
            Err(err) => {
                let safe_err = sanitize_error_for_log(&ApplicationError::from(err));
                trace.diagnostics.push(format!(
                    "planner agent_search_hydrate_entries_error: {safe_err}"
                ));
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

    let mut newly_discovered_rows = Vec::<String>::new();
    let mut existing_rows = Vec::<String>::new();
    let mut newly_discovered_count = 0usize;

    let slate_top_non_skill = state
        .candidate_slate
        .iter()
        .filter(|c| {
            c.unit.unit_kind != tt_domain::models::world_info::compiler::UnitKind::SkillDirective
                && c.score.is_finite()
        })
        .map(|c| c.score)
        .fold(0.0_f32, f32::max);
    let fallback_relevance_floor = (slate_top_non_skill * 0.65).max(1.55);

    for hit in candidate_hits {
        let unit = hit.unit.clone();
        let unit_id = unit.unit_id.clone();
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

        let eval_result = if let Some(existing) = state.candidates_by_id.get(&unit_id) {
            check_agent_candidate_admissible(existing, &header, state)
        } else {
            let evaluated = evaluate_router_lookup_unit_candidate(
                &unit,
                &entry_rec,
                &header,
                state,
                query_signals,
            );
            check_agent_candidate_admissible(&evaluated, &header, state)
        };

        let mut eval = match eval_result {
            Ok(guarded) => guarded,
            Err(diag_tag) => {
                trace.diagnostics.push(format!(
                    "planner agent_search_inadmissible_rejected: {} ({diag_tag})",
                    sanitize_text_for_log(&unit_id)
                ));
                continue;
            }
        };

        let boost = normalize_agent_hit_score(&hit).max(fallback_relevance_floor);
        eval.score = eval.score.max(boost);
        eval.lexical_evidence = eval.lexical_evidence.max(boost);
        eval.has_strong_specific_lexical_evidence = true;
        if hit.via_fts {
            eval.push_reason(CandidateReason::LexicalFts);
        }
        if hit.via_vector {
            eval.push_reason(CandidateReason::VectorSemantic);
        }

        let row = format_search_observation_row(&eval.unit);
        let was_new_to_slate = register_unit_in_state(state, eval, true);
        if was_new_to_slate {
            newly_discovered_count += 1;
            trace.agent_units_discovered = trace.agent_units_discovered.saturating_add(1);
            newly_discovered_rows.push(row);
        } else {
            existing_rows.push(row);
        }
    }

    let mut obs = String::new();
    let logged_queries: Vec<String> = fresh_queries
        .iter()
        .map(|q| sanitize_text_for_log(q))
        .collect();
    let mut rows: Vec<String> = newly_discovered_rows
        .into_iter()
        .chain(existing_rows)
        .take(MAX_AGENT_SEARCH_OBSERVATION_ROWS_PER_STEP)
        .collect();

    if rows.is_empty() {
        obs.push_str(&format!(
            "SEARCH_RESULTS [{}]: (0 命中)\n",
            logged_queries.join(", ")
        ));
    } else {
        obs.push_str(&format!(
            "SEARCH_RESULTS [{}] (new={newly_discovered_count}):\n",
            logged_queries.join(", ")
        ));
        for row in rows.drain(..) {
            obs.push_str(&row);
            obs.push('\n');
        }
    }

    trace.diagnostics.push(format!(
        "agent_search_units: queries=[{}] discovered={newly_discovered_count}",
        logged_queries.join(", ")
    ));
    (obs, newly_discovered_count)
}

fn register_unit_in_state(
    state: &mut IndexedRetrievalState,
    eval: CandidateEval,
    push_to_slate: bool,
) -> bool {
    let unit_id = eval.unit.unit_id.clone();
    let entry_key = (eval.unit.book_name.clone(), eval.unit.uid);
    let entry_total_tokens = eval.entry_total_tokens;

    state.candidates_by_id.insert(unit_id.clone(), eval.clone());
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
        .entry(entry_key)
        .and_modify(|total| *total = (*total).max(entry_total_tokens))
        .or_insert(entry_total_tokens);

    if !push_to_slate {
        return false;
    }
    if let Some(existing_slot) = state
        .candidate_slate
        .iter_mut()
        .find(|c| c.unit.unit_id == unit_id)
    {
        *existing_slot = eval;
        false
    } else {
        state.candidate_slate.push(eval);
        true
    }
}

fn format_search_observation_row(unit: &CompiledUnit) -> String {
    let summary = if unit.requires_runtime_eval
        || unit.compact_text.contains(DYNAMIC_EJS_RUNTIME_MARKER)
        || has_dynamic_ejs_logic(&unit.compact_text)
    {
        DYNAMIC_EJS_AGENT_PLACEHOLDER.to_string()
    } else {
        clip_chars(&collapse_whitespace(&unit.compact_text), 220)
    };
    format!(
        "- {} | {} | {} | {} | {}",
        unit.unit_id,
        collapse_whitespace(&unit.book_name),
        unit.unit_kind.as_str(),
        clip_chars(&collapse_whitespace(&unit.title), 48),
        summary,
    )
}

fn clip_chars(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut chars = s.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let mut out: String = prefix.chars().take(max_chars.saturating_sub(1)).collect();
        out.push('…');
        out
    } else {
        prefix
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    use async_trait::async_trait;
    use tokio::sync::Mutex;

    use crate::errors::ApplicationError;
    use crate::services::world_compiler_service::WorldCompilerService;
    use crate::services::world_compiler_service::llm_client::{
        CompilerLlmRequest, CompilerLlmResponse, WorldCompilerLlmClient,
    };
    use crate::services::world_compiler_service::offline_compiler::CompileBooksOptions;
    use crate::services::world_compiler_service::planner::retrieval::{
        build_book_scope_by_name, ordered_unique_book_names, retrieve_and_score_candidates,
    };
    use crate::services::world_compiler_service::planner::router_lookup_tests::{
        StubWorldCompilerRepo, StubWorldInfoRepo, make_entry,
    };
    use crate::services::world_compiler_service::planner::signals::build_query_signals;
    use crate::services::world_compiler_service::planner::{
        PlannedWorldContextRequest, WorldCompilerTurnTrace,
    };
    use tt_domain::errors::DomainError;
    use tt_domain::models::world_info::WorldBookScope;
    use tt_domain::models::world_info::compiler::{
        CompiledBookManifest, CompiledEntryBundle, CompiledEntryRecord, CompiledTriple,
        CompiledUnit, CompilerSourceMode, EntryAudience, EntrySemanticRole, TripleViewKind,
        UnitKind, WORLD_IR_VERSION,
    };
    use tt_domain::models::world_info::distill::estimate_tokens_fast;
    use tt_ports::repositories::world_compiler_repository::{
        BookManifestUpdate, CompiledUnitFtsHit, WorldCompilerRepository,
    };

    type StepHandler = Box<
        dyn Fn(usize, &CompilerLlmRequest) -> Result<CompilerLlmResponse, ApplicationError>
            + Send
            + Sync,
    >;

    struct ScriptedAgentLlmClient {
        handler: StepHandler,
        captured_requests: Mutex<Vec<CompilerLlmRequest>>,
        call_count: AtomicUsize,
    }

    impl ScriptedAgentLlmClient {
        fn new<F>(handler: F) -> Self
        where
            F: Fn(usize, &CompilerLlmRequest) -> Result<CompilerLlmResponse, ApplicationError>
                + Send
                + Sync
                + 'static,
        {
            Self {
                handler: Box::new(handler),
                captured_requests: Mutex::new(Vec::new()),
                call_count: AtomicUsize::new(0),
            }
        }
    }

    #[async_trait]
    impl WorldCompilerLlmClient for ScriptedAgentLlmClient {
        async fn complete(
            &self,
            request: CompilerLlmRequest,
        ) -> Result<CompilerLlmResponse, ApplicationError> {
            let step_idx = self.call_count.fetch_add(1, Ordering::SeqCst) + 1;
            self.captured_requests.lock().await.push(request.clone());
            (self.handler)(step_idx, &request)
        }
    }

    fn ok_resp(
        json: serde_json::Value,
        prompt_tokens: usize,
        completion_tokens: usize,
    ) -> Result<CompilerLlmResponse, ApplicationError> {
        Ok(CompilerLlmResponse {
            text: json.to_string(),
            prompt_tokens,
            completion_tokens,
        })
    }

    fn all_followup_user_text(req: &CompilerLlmRequest) -> String {
        req.followup_messages
            .iter()
            .filter(|(role, _)| role == "user")
            .map(|(_, content)| content.as_str())
            .collect::<Vec<_>>()
            .join("\n---\n")
    }

    fn last_followup_user_text(req: &CompilerLlmRequest) -> &str {
        req.followup_messages
            .iter()
            .rev()
            .find(|(role, _)| role == "user")
            .map(|(_, content)| content.as_str())
            .unwrap_or("")
    }

    struct DelayedAgentLlmClient {
        delay: std::time::Duration,
        call_count: AtomicUsize,
    }

    #[async_trait]
    impl WorldCompilerLlmClient for DelayedAgentLlmClient {
        async fn complete(
            &self,
            _request: CompilerLlmRequest,
        ) -> Result<CompilerLlmResponse, ApplicationError> {
            self.call_count.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(self.delay).await;
            ok_resp(
                serde_json::json!({
                    "action": "finish",
                    "rejected_false_positives": [],
                    "selected_world_facts": [],
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": [],
                    "lookup_queries": [],
                    "synthesized_craft_and_rules": null
                }),
                100,
                20,
            )
        }
    }

    #[tokio::test]
    async fn simple_grounded_turn_skips_agent_with_zero_llm_calls() {
        let book = "单步测试书";
        let entry = make_entry(
            book,
            1,
            "阿米娅档案",
            &["阿米娅"],
            "阿米娅是罗德岛公开领导人，随身携带黑色法杖，代号 AMIYA-ONE-STEP。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo.put_book(book, 1, vec![entry]).await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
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
            .unwrap();

        let mock_llm = ScriptedAgentLlmClient::new(|step, _| {
            panic!("sufficiency gate must skip LLM on clean grounded turn (got step {step})")
        });

        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "阿米娅现在手里拿着什么？".to_string(),
            token_budget: 2000,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            ..Default::default()
        };

        let result = service
            .plan_world_context(&req, Some(&mock_llm))
            .await
            .expect("simple grounded turn succeeds with zero LLM calls");

        assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 0);
        assert!(result.trace.agent_skipped_sufficient);
        assert_eq!(
            result.trace.agent_skip_reason.as_deref(),
            Some("local_evidence_sufficient")
        );
        assert!(!result.trace.agent_zero_hit_rescue);
        assert_eq!(result.trace.agent_steps_used, 0);
        assert_eq!(result.trace.agent_tool_calls, 0);
        assert_eq!(result.trace.reconstructor_prompt_tokens, 0);
        assert_eq!(result.trace.reconstructor_completion_tokens, 0);
        assert!(result.brief.text.contains("AMIYA-ONE-STEP"));
    }

    #[tokio::test]
    async fn ambiguous_or_compressed_turn_invokes_agent_and_finishes_in_one_step_when_sufficient() {
        let book = "压缩单步收敛书";
        let long_body = format!(
            "{} 末端核心校验码 AMIYA-COMPRESSED-1STEP。",
            "阿米娅在罗德岛舰桥主持作战会议并审阅各地干员发回的源石灾害监测与物资调配报告。"
                .repeat(22)
        );
        let entry = make_entry(book, 1, "阿米娅档案", &["阿米娅"], &long_body, false, false);

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo.put_book(book, 1, vec![entry]).await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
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
            .unwrap();

        let units = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 1)])
            .await
            .unwrap();
        assert!(
            units.iter().any(super::is_compressed_unit),
            "fixture must produce at least one COMPRESSED unit to exercise the sufficiency gate"
        );
        let all_u1_ids: Vec<String> = units.into_iter().map(|u| u.unit_id).collect();
        let all_u1_clone = all_u1_ids.clone();

        let mock_llm = ScriptedAgentLlmClient::new(move |step, req| {
            assert_eq!(step, 1);
            assert!(req.system_prompt.contains("action: \"finish\""));
            assert!(req.system_prompt.contains("[FINAL STEP]"));
            assert!(req.user_prompt.contains(&all_u1_clone[0]));
            assert!(req.user_prompt.contains("COMPRESSED"));
            assert!(req.followup_messages.is_empty());
            ok_resp(
                serde_json::json!({
                    "action": "finish",
                    "rejected_false_positives": [],
                    "selected_world_facts": all_u1_clone,
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": all_u1_clone,
                    "lookup_queries": [],
                    "synthesized_craft_and_rules": null
                }),
                180,
                55,
            )
        });

        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "阿米娅刚才在舰桥上确认了什么？".to_string(),
            token_budget: 3000,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            ..Default::default()
        };

        let result = service
            .plan_world_context(&req, Some(&mock_llm))
            .await
            .expect("compressed turn invokes agent and finishes in 1 step");

        assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 1);
        assert!(!result.trace.agent_skipped_sufficient);
        assert_eq!(result.trace.agent_steps_used, 1);
        assert_eq!(result.trace.agent_tool_calls, 0);
        assert_eq!(result.trace.agent_units_discovered, 0);
        assert_eq!(result.trace.reconstructor_prompt_tokens, 180);
        assert_eq!(result.trace.reconstructor_completion_tokens, 55);
        assert!(result.brief.text.contains("AMIYA-COMPRESSED-1STEP"));
    }

    #[tokio::test]
    async fn zero_hit_turn_wakes_agent_for_semantic_rescue() {
        let book = "隐秘秘典";
        let entry = make_entry(
            book,
            1,
            "绯红祈祷法",
            &["绯红祈祷法"],
            "绯红祈祷法：赤色天象降临之际，咏唱秘典咒文 RED-RESCUE-999 可激活王族印记。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo.put_book(book, 1, vec![entry]).await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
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
            .unwrap();

        let u1 = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 1)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();
        let u1_clone = u1.clone();

        let mock_llm = ScriptedAgentLlmClient::new(move |step, req| match step {
            1 => {
                assert!(
                    req.user_prompt.contains("BOOKS:") && req.user_prompt.contains("隐秘秘典"),
                    "zero-hit rescue Step 1 must include BOOKS manifests:\n{}",
                    req.user_prompt
                );
                assert!(
                    req.user_prompt.contains("CANDIDATES (0):"),
                    "zero-hit rescue Step 1 must report CANDIDATES (0):\n{}",
                    req.user_prompt
                );
                assert!(req.followup_messages.is_empty());
                ok_resp(
                    serde_json::json!({
                        "action": "tool_call",
                        "search_units": ["绯红祈祷法"],
                        "read_unit_context": []
                    }),
                    120,
                    25,
                )
            }
            2 => {
                let obs = last_followup_user_text(req);
                assert!(
                    obs.contains(&u1_clone) && obs.contains("RED-RESCUE-999"),
                    "Step 2 follow-up must deliver rescued search hit:\n{obs}"
                );
                ok_resp(
                    serde_json::json!({
                        "action": "finish",
                        "rejected_false_positives": [],
                        "selected_world_facts": [u1_clone],
                        "selected_characters": [],
                        "selected_skills": [],
                        "selected_references": [],
                        "need_verbatim_spans": [u1_clone],
                        "lookup_queries": [],
                        "synthesized_craft_and_rules": null
                    }),
                    190,
                    45,
                )
            }
            other => panic!("unexpected step {other}"),
        });

        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "今晚月亮圆了，我想用那套古老的仪轨唤醒沉睡的力量。".to_string(),
            token_budget: 2000,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            ..Default::default()
        };

        let result = service
            .plan_world_context(&req, Some(&mock_llm))
            .await
            .expect("zero-hit rescue succeeds");

        assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 2);
        assert!(result.trace.agent_zero_hit_rescue);
        assert!(!result.trace.agent_skipped_sufficient);
        assert_eq!(result.trace.agent_steps_used, 2);
        assert_eq!(result.trace.agent_tool_calls, 1);
        assert_eq!(result.trace.agent_units_discovered, 1);
        assert!(
            result.brief.text.contains("RED-RESCUE-999"),
            "rescued entry must be verbatim injected into <scene_brief>:\n{}",
            result.brief.text
        );

        // Tiny `< 4`-char utterance like `"嗯"` must NOT wake the Agent.
        let tiny_llm = ScriptedAgentLlmClient::new(|step, _| {
            panic!("tiny utterance must not wake zero-hit rescue Agent (got step {step})")
        });
        let tiny_req = PlannedWorldContextRequest {
            user_input: "嗯".to_string(),
            ..req
        };
        let tiny_res = service
            .plan_world_context(&tiny_req, Some(&tiny_llm))
            .await
            .expect("tiny zero-hit turn succeeds without LLM");
        assert_eq!(tiny_llm.call_count.load(Ordering::SeqCst), 0);
        assert!(!tiny_res.trace.agent_zero_hit_rescue);
        assert_eq!(tiny_res.trace.agent_steps_used, 0);
        assert!(tiny_res.brief.text.is_empty());
    }

    #[tokio::test]
    async fn multistep_agent_preserves_byte_identical_kv_prefix_across_steps() {
        let book = "前缀缓存秘典";
        let e1 = make_entry(
            book,
            1,
            "玄冰钥匙",
            &["玄冰钥匙"],
            "玄冰钥匙表面刻有编号 ICE-KEY-01，唯有在【极夜密室】中才会产生共鸣。",
            false,
            false,
        );
        let e2 = make_entry(
            book,
            2,
            "极夜密室",
            &["极夜密室"],
            "极夜密室位于霜塔底层，密码 POLAR-CHAMBER-02，内部供奉着【霜冠法典】。",
            false,
            false,
        );
        let e3 = make_entry(
            book,
            3,
            "霜冠法典",
            &["霜冠法典"],
            "霜冠法典记录了寒霜禁咒 FROST-CODEX-03。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo.put_book(book, 1, vec![e1, e2, e3]).await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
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
            .unwrap();

        let u1 = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 1)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();
        let u2 = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 2)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();
        let u3 = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 3)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();

        let (u1_c, u2_c, u3_c) = (u1.clone(), u2.clone(), u3.clone());
        let mock_llm = ScriptedAgentLlmClient::new(move |step, _| match step {
            1 => ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "read_unit_context": [u1_c],
                    "search_units": ["极夜密室"]
                }),
                140,
                30,
            ),
            2 => ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "read_unit_context": [u2_c],
                    "search_units": ["霜冠法典"]
                }),
                220,
                32,
            ),
            3 => ok_resp(
                serde_json::json!({
                    "action": "finish",
                    "rejected_false_positives": [],
                    "selected_world_facts": [u1_c, u2_c, u3_c],
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": [u1_c, u2_c, u3_c],
                    "lookup_queries": [],
                    "synthesized_craft_and_rules": null
                }),
                290,
                60,
            ),
            other => panic!("unexpected step {other}"),
        });

        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "我取出玄冰钥匙观察上面的刻痕。".to_string(),
            token_budget: 3500,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            ..Default::default()
        };

        let result = service
            .plan_world_context(&req, Some(&mock_llm))
            .await
            .expect("3-step KV prefix reuse succeeds");

        assert_eq!(result.trace.agent_steps_used, 3);
        for marker in ["ICE-KEY-01", "POLAR-CHAMBER-02", "FROST-CODEX-03"] {
            assert!(result.brief.text.contains(marker));
        }

        let captured = mock_llm.captured_requests.lock().await;
        assert_eq!(captured.len(), 3);

        // `system_prompt` and Step 1 `user_prompt` MUST be 100% byte-identical across Steps 1..3.
        assert_eq!(captured[0].system_prompt, captured[1].system_prompt);
        assert_eq!(captured[0].system_prompt, captured[2].system_prompt);
        assert_eq!(captured[0].user_prompt, captured[1].user_prompt);
        assert_eq!(captured[0].user_prompt, captured[2].user_prompt);

        // `followup_messages` must grow strictly monotonically as `[assistant, user, assistant, user]`.
        assert!(captured[0].followup_messages.is_empty());
        assert_eq!(captured[1].followup_messages.len(), 2);
        assert_eq!(captured[1].followup_messages[0].0, "assistant");
        assert_eq!(captured[1].followup_messages[1].0, "user");
        assert!(!captured[1].followup_messages[1].1.contains("[FINAL STEP]"));

        assert_eq!(captured[2].followup_messages.len(), 4);
        // Step 2's follow-up prefix MUST remain byte-identical inside Step 3's follow-up!
        assert_eq!(
            captured[2].followup_messages[0..2],
            captured[1].followup_messages[0..2]
        );
        assert_eq!(captured[2].followup_messages[2].0, "assistant");
        assert_eq!(captured[2].followup_messages[3].0, "user");
        assert!(
            captured[2].followup_messages[3].1.contains("[FINAL STEP]"),
            "final-step forced-finish cue must live inside final follow-up user message:\n{}",
            captured[2].followup_messages[3].1
        );
    }

    #[tokio::test(start_paused = true)]
    async fn agent_total_token_budget_and_timeout_gracefully_cap_and_fallback() {
        let book = "预算熔断书";
        let e1 = make_entry(
            book,
            1,
            "银月圣坛",
            &["银月圣坛"],
            "银月圣坛位于白塔之巅，编号 BUDGET-ALTAR-1，由【白塔守夜人】看守。",
            false,
            false,
        );
        let e2 = make_entry(
            book,
            2,
            "白塔守夜人",
            &["白塔守夜人"],
            "白塔守夜人是隐居钟楼的古老护卫，掌管永熄秘火 BUDGET-WATCHER-2。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo.put_book(book, 1, vec![e1, e2]).await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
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
            .unwrap();

        let u1 = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 1)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();
        let u2 = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 2)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();

        let base_req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "我登上银月圣坛仰望星空。".to_string(),
            token_budget: 2500,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            ..Default::default()
        };

        // Case A: Hard `agent_max_total_tokens` cap exhausted after Step 1 -> stops before Step 2
        // and cleanly falls back to deterministic local plan (including Step 1's discovered unit!).
        let over_budget_llm = ScriptedAgentLlmClient::new(|step, _| {
            assert_eq!(step, 1, "token budget cap must prevent Step 2 LLM call");
            ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "search_units": ["白塔守夜人"],
                    "read_unit_context": []
                }),
                1_750,
                350,
            )
        });
        let req_hard_cap = PlannedWorldContextRequest {
            agent_max_total_tokens: 2_000,
            ..base_req.clone()
        };
        let res_hard_cap = service
            .plan_world_context(&req_hard_cap, Some(&over_budget_llm))
            .await
            .expect("hard token budget cap falls back cleanly");
        assert_eq!(over_budget_llm.call_count.load(Ordering::SeqCst), 1);
        assert!(res_hard_cap.trace.agent_budget_capped);
        assert_eq!(
            res_hard_cap.trace.agent_skip_reason.as_deref(),
            Some("agent_token_budget_exhausted")
        );
        assert!(res_hard_cap.brief.text.contains("BUDGET-ALTAR-1"));
        assert!(res_hard_cap.brief.text.contains("BUDGET-WATCHER-2"));

        // Case B: Soft headroom cap (`remaining_tokens < 2_000` with `agent_max_steps = 4`) forces
        // Step 2 to converge directly via `[FINAL STEP]` instead of burning Steps 3..4, while
        // still fitting Step 2's pre-send admission with a dynamically shrunk `max_tokens`.
        let (u1_c, u2_c) = (u1.clone(), u2.clone());
        let headroom_llm = ScriptedAgentLlmClient::new(move |step, req| match step {
            1 => ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "search_units": ["白塔守夜人"],
                    "read_unit_context": []
                }),
                1_600,
                200,
            ),
            2 => {
                assert!(
                    last_followup_user_text(req).contains("[FINAL STEP]"),
                    "low headroom must inject [FINAL STEP] before Step 2"
                );
                assert!(
                    req.max_tokens < super::RECONSTRUCTOR_MAX_TOKENS,
                    "Step 2 max_tokens must dynamically shrink to fit remaining budget, got {}",
                    req.max_tokens
                );
                ok_resp(
                    serde_json::json!({
                        "action": "finish",
                        "rejected_false_positives": [],
                        "selected_world_facts": [u1_c, u2_c],
                        "selected_characters": [],
                        "selected_skills": [],
                        "selected_references": [],
                        "need_verbatim_spans": [u1_c, u2_c],
                        "lookup_queries": [],
                        "synthesized_craft_and_rules": null
                    }),
                    1_500,
                    120,
                )
            }
            other => panic!("unexpected step {other} after early convergence"),
        });
        let req_headroom = PlannedWorldContextRequest {
            agent_max_steps: 4,
            agent_max_total_tokens: 4_000,
            ..base_req.clone()
        };
        let res_headroom = service
            .plan_world_context(&req_headroom, Some(&headroom_llm))
            .await
            .expect("headroom early convergence succeeds");
        assert_eq!(
            headroom_llm.call_count.load(Ordering::SeqCst),
            2,
            "headroom trace: {:?}",
            res_headroom.trace
        );
        assert!(res_headroom.trace.agent_budget_capped);
        assert!(res_headroom.brief.text.contains("BUDGET-ALTAR-1"));
        assert!(res_headroom.brief.text.contains("BUDGET-WATCHER-2"));

        // Case C: Hard wall-clock `agent_timeout_ms` timeout with a delayed mock LLM client ->
        // cleanly caps and falls back to deterministic local plan with zero error.
        let delayed_llm = DelayedAgentLlmClient {
            delay: std::time::Duration::from_millis(2_500),
            call_count: AtomicUsize::new(0),
        };
        let req_timeout = PlannedWorldContextRequest {
            agent_timeout_ms: 2_000,
            ..base_req
        };
        let res_timeout = service
            .plan_world_context(&req_timeout, Some(&delayed_llm))
            .await
            .expect("agent wall-clock timeout falls back cleanly");
        assert_eq!(delayed_llm.call_count.load(Ordering::SeqCst), 1);
        assert!(res_timeout.trace.agent_budget_capped);
        assert_eq!(
            res_timeout.trace.agent_skip_reason.as_deref(),
            Some("agent_timeout")
        );
        assert!(
            res_timeout
                .trace
                .diagnostics
                .iter()
                .any(|d| d.contains("agent_timeout")),
            "expected agent_timeout diagnostic, got: {:?}",
            res_timeout.trace.diagnostics
        );
        assert!(res_timeout.brief.text.contains("BUDGET-ALTAR-1"));
    }

    #[tokio::test]
    async fn four_hop_rp_chain_discovers_and_injects_all_four_units_verbatim() {
        let book = "赤月秘典";
        let e1 = make_entry(
            book,
            1,
            "滴血银匕",
            &["滴血银匕"],
            concat!(
                "滴血银匕是猩红议会以陨铁与秘银合铸的祭仪短刃，护手呈双翼弯月造型，常年保存在静谧圣堂的黑曜石匣中。\n",
                "平时它只是一柄手感冰凉的古董短刀，刀身暗淡无光，只有熟悉古纹学的学者才能辨认出剑格内侧的微雕印记。\n",
                "刃脊深处刻有铭文编号 DAGGER-01，记载着这柄短刃唯有在【月蚀仪式】开启时才会渗出冷冽银辉。"
            ),
            false,
            false,
        );
        let e2 = make_entry(
            book,
            2,
            "月蚀仪式",
            &["月蚀仪式"],
            concat!(
                "月蚀仪式是绯红教会传承千年的午夜秘仪，须于满月掩影之时在钟楼祭坛点亮三盏铜灯。\n",
                "主祭者需于子夜诵念仪式口令 ECLIPSE-02，仪典辉光会唤醒受术者体内沉睡的【赤月血脉】，",
                "令绯红印记在月影之下重燃。"
            ),
            false,
            false,
        );
        let e3 = make_entry(
            book,
            3,
            "赤月血脉",
            &["赤月血脉"],
            "赤月血脉源自初代绯红王族，苏醒者瞳孔浮现血脉秘纹 CRIMSON-03，能在月影下短暂凝滞时间流速。",
            false,
            false,
        );
        let e4 = make_entry(
            book,
            4,
            "觉醒检定规则",
            &["觉醒检定规则"],
            "觉醒检定规则：执行检定公式 2d6+意志>=12（编号 AWAKEN-04），成功则完全掌控血脉之力，失败则承受一回合猩红反噬。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo.put_book(book, 1, vec![e1, e2, e3, e4]).await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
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
            .unwrap();

        let u_dagger = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 1)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();
        let u_ritual = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 2)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();
        let u_bloodline = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 3)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();
        let u_awakening = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 4)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();

        let d1 = u_dagger.clone();
        let r1 = u_ritual.clone();
        let b1 = u_bloodline.clone();
        let a1 = u_awakening.clone();

        let mock_llm = ScriptedAgentLlmClient::new(move |step, req| match step {
            1 => {
                assert!(req.user_prompt.contains(&d1));
                assert!(
                    !req.user_prompt.contains(&r1),
                    "Step 1 should not include r1 ({r1}); prompt:\n{}",
                    req.user_prompt
                );
                assert!(!req.user_prompt.contains(&b1));
                assert!(req.followup_messages.is_empty());
                ok_resp(
                    serde_json::json!({
                        "action": "tool_call",
                        "read_unit_context": [d1],
                        "search_units": ["月蚀仪式"]
                    }),
                    150,
                    30,
                )
            }
            2 => {
                let obs = last_followup_user_text(req);
                assert!(
                    obs.contains("DAGGER-01"),
                    "Step 2 must receive verbatim read_unit_context for u_dagger in followup_messages:\n{obs}"
                );
                assert!(
                    obs.contains(&r1),
                    "Step 2 must receive search_units hit for u_ritual in followup_messages:\n{obs}"
                );
                ok_resp(
                    serde_json::json!({
                        "action": "tool_call",
                        "read_unit_context": [r1],
                        "search_units": ["赤月血脉", "觉醒检定规则"]
                    }),
                    240,
                    35,
                )
            }
            3 => {
                let obs = last_followup_user_text(req);
                assert!(
                    obs.contains("[FINAL STEP]") && obs.contains("这是最后一步"),
                    "Step 3 follow-up user message must instruct final-step finish:\n{obs}"
                );
                assert!(obs.contains("ECLIPSE-02"));
                assert!(obs.contains(&b1));
                assert!(obs.contains(&a1));
                ok_resp(
                    serde_json::json!({
                        "action": "finish",
                        "rejected_false_positives": [],
                        "selected_world_facts": [d1, r1, b1],
                        "selected_characters": [],
                        "selected_skills": [a1],
                        "selected_references": [],
                        "need_verbatim_spans": [d1, r1, b1, a1],
                        "lookup_queries": [],
                        "synthesized_craft_and_rules": null
                    }),
                    320,
                    70,
                )
            }
            other => panic!("unexpected agent step {other}"),
        });

        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "我拔出滴血银匕，仔细端详匕身上的奇异纹路。".to_string(),
            token_budget: 4000,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            ..Default::default()
        };

        let result = service
            .plan_world_context(&req, Some(&mock_llm))
            .await
            .expect("4-hop agent plan succeeds");

        assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 3);
        assert_eq!(result.trace.agent_steps_used, 3);
        assert_eq!(result.trace.agent_tool_calls, 4);
        assert!(
            result.trace.agent_units_discovered >= 2,
            "expected at least u_ritual & u_bloodline newly discovered, got {}",
            result.trace.agent_units_discovered
        );
        assert_eq!(result.trace.reconstructor_prompt_tokens, 150 + 240 + 320);
        assert_eq!(result.trace.reconstructor_completion_tokens, 30 + 35 + 70);

        for marker in ["DAGGER-01", "ECLIPSE-02", "CRIMSON-03", "AWAKEN-04"] {
            assert!(
                result.brief.text.contains(marker),
                "missing verbatim marker {marker} in <scene_brief>:\n{}",
                result.brief.text
            );
        }
        for uid in 1..=4 {
            assert!(
                result
                    .admitted_entry_keys
                    .contains(&(book.to_string(), uid)),
                "missing admitted entry uid={uid}: {:?}",
                result.admitted_entry_keys
            );
        }
    }

    #[tokio::test]
    async fn legacy_actionless_json_parses_identically_as_finish() {
        let book = "兼容测试书";
        let entry = make_entry(
            book,
            1,
            "星轨灯塔",
            &["星轨灯塔"],
            "星轨灯塔矗立在北境冰原尽头，编号 LIGHTHOUSE-LEGACY，归属【北境守望协议】管辖。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo.put_book(book, 1, vec![entry]).await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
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
            .unwrap();

        let u1 = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 1)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();
        let u1_clone = u1.clone();

        // No `"action"` key at all (legacy Reconstructor JSON schema).
        let mock_llm = ScriptedAgentLlmClient::new(move |step, _| {
            assert_eq!(step, 1);
            ok_resp(
                serde_json::json!({
                    "rejected_false_positives": [],
                    "selected_world_facts": [u1_clone],
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": [u1_clone],
                    "lookup_queries": [],
                    "synthesized_craft_and_rules": null
                }),
                110,
                40,
            )
        });

        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "我们正在走向星轨灯塔。".to_string(),
            token_budget: 2000,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            ..Default::default()
        };

        let result = service
            .plan_world_context(&req, Some(&mock_llm))
            .await
            .expect("legacy JSON succeeds");

        assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 1);
        assert_eq!(result.trace.agent_steps_used, 1);
        assert_eq!(result.trace.agent_tool_calls, 0);
        assert!(result.brief.text.contains("LIGHTHOUSE-LEGACY"));

        // Also verify single-pass mode (`adaptive_retrieval_agent_enabled: false`).
        let single_pass_llm = ScriptedAgentLlmClient::new(move |step, req| {
            assert_eq!(step, 1);
            assert!(!req.system_prompt.contains("tool_call"));
            ok_resp(
                serde_json::json!({
                    "rejected_false_positives": [],
                    "selected_world_facts": [u1],
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": [],
                    "lookup_queries": [],
                    "synthesized_craft_and_rules": null
                }),
                95,
                32,
            )
        });
        let single_req = PlannedWorldContextRequest {
            adaptive_retrieval_agent_enabled: false,
            ..req
        };
        let single_res = service
            .plan_world_context(&single_req, Some(&single_pass_llm))
            .await
            .expect("single-pass succeeds");
        assert_eq!(single_pass_llm.call_count.load(Ordering::SeqCst), 1);
        assert_eq!(single_res.trace.agent_steps_used, 1);
        assert_eq!(single_res.trace.agent_tool_calls, 0);
    }

    #[tokio::test]
    async fn read_unit_context_blocks_ineligible_nonexistent_and_raw_dynamic_ejs() {
        let book = "安全护栏书";
        let e1 = make_entry(
            book,
            1,
            "滴血银匕",
            &["滴血银匕"],
            "滴血银匕基础档案 SAFE-DAGGER-1。",
            false,
            false,
        );
        let e2_disabled = make_entry(
            book,
            2,
            "禁用秘档",
            &["禁用秘档"],
            "禁用秘档绝密内容 INELIGIBLE_SECRET_2。",
            false,
            true,
        );
        let e3_dyn_raw = make_entry(
            book,
            3,
            "动态状态卡",
            &["滴血银匕"],
            "<% const secretVar = getvar('secret_ejs_code'); if (secretVar) { %>DYNAMIC_RAW_LEAK<% } %>",
            false,
            false,
        );
        let e4_dyn_preeval = make_entry(
            book,
            4,
            "已求值状态卡",
            &["滴血银匕"],
            "<% if (getvar('hp') > 0) { %>RAW_PREEVAL_CODE<% } %>",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo
            .put_book(
                book,
                1,
                vec![e1, e2_disabled.clone(), e3_dyn_raw, e4_dyn_preeval],
            )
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
            .unwrap();

        // Seed stale IR for disabled entry 2 to verify `ineligible_entries` still blocks reads.
        let u2_disabled = format!("{book}#2#u00:core");
        compiler_repo
            .upsert_compiled_entry_bundle(CompiledEntryBundle {
                entry: CompiledEntryRecord {
                    book_name: book.to_string(),
                    uid: 2,
                    content_sha256: e2_disabled.content_sha256.clone(),
                    input_fingerprint: "fp-2".to_string(),
                    ir_version: WORLD_IR_VERSION,
                    role_kind: EntrySemanticRole::DeclarativeEntity,
                    audience: EntryAudience::Foreground,
                    compiler_mode: CompilerSourceMode::LocalHeuristic,
                    core_card: "禁用秘档".to_string(),
                    disambiguation_hints: Vec::new(),
                    guarded_external_predicate: None,
                    requires_runtime_eval: false,
                    compiled_at_ms: 1,
                },
                units: vec![CompiledUnit {
                    unit_id: u2_disabled.clone(),
                    book_name: book.to_string(),
                    uid: 2,
                    content_sha256: e2_disabled.content_sha256.clone(),
                    unit_kind: UnitKind::EntityFacet,
                    facet: "core".to_string(),
                    domain_slot: "entity:core".to_string(),
                    exclusive_group: String::new(),
                    title: "禁用秘档".to_string(),
                    compact_text: e2_disabled.content.clone(),
                    activation_condition: String::new(),
                    termination_condition: String::new(),
                    trigger_intents: Vec::new(),
                    byte_start: 0,
                    byte_end: e2_disabled.content.len(),
                    token_count: estimate_tokens_fast(&e2_disabled.content),
                    requires_runtime_eval: false,
                }],
                triples: Vec::new(),
            })
            .await
            .unwrap();

        let u1 = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 1)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();
        let u3 = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 3)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();
        let u4 = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 4)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();

        let u1_c = u1.clone();
        let u2_c = u2_disabled.clone();
        let u3_c = u3.clone();
        let u4_c = u4.clone();

        let mock_llm = ScriptedAgentLlmClient::new(move |step, req| match step {
            1 => ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "read_unit_context": [u2_c, "不存在书#999#u00:core", u3_c, u4_c],
                    "search_units": []
                }),
                140,
                30,
            ),
            2 => {
                let obs = all_followup_user_text(req);
                assert!(
                    !obs.contains("INELIGIBLE_SECRET_2")
                        && !req.user_prompt.contains("INELIGIBLE_SECRET_2"),
                    "disabled entry must never be read into observation"
                );
                assert!(
                    !obs.contains("<%")
                        && !obs.contains("secret_ejs_code")
                        && !obs.contains("DYNAMIC_RAW_LEAK"),
                    "raw dynamic EJS code must NEVER leak into Agent observation:\n{obs}"
                );
                assert!(
                    obs.contains("[动态 EJS 模板：运行时按当前状态求值]"),
                    "unevaluated dynamic EJS must show safe placeholder:\n{obs}"
                );
                assert!(
                    obs.contains("PRE_EVAL_SAFE_TEXT_4"),
                    "pre-evaluated dynamic EJS should show pre-evaluated text:\n{obs}"
                );
                ok_resp(
                    serde_json::json!({
                        "action": "finish",
                        "rejected_false_positives": [],
                        "selected_world_facts": [u1_c],
                        "selected_characters": [],
                        "selected_skills": [],
                        "selected_references": [],
                        "need_verbatim_spans": [],
                        "lookup_queries": [],
                        "synthesized_craft_and_rules": null
                    }),
                    200,
                    40,
                )
            }
            other => panic!("unexpected step {other}"),
        });

        let mut pre_eval = HashMap::new();
        pre_eval.insert((book.to_string(), 4), "PRE_EVAL_SAFE_TEXT_4".to_string());

        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "检查滴血银匕状态。".to_string(),
            token_budget: 2000,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 2,
            pre_evaluated_entries: pre_eval,
            ..Default::default()
        };

        let result = service
            .plan_world_context(&req, Some(&mock_llm))
            .await
            .expect("safe read succeeds");

        assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 2);
        assert!(result.brief.text.contains("SAFE-DAGGER-1"));
        assert!(!result.brief.text.contains("INELIGIBLE_SECRET_2"));
        assert!(!result.brief.text.contains("DYNAMIC_RAW_LEAK"));
    }

    #[tokio::test]
    async fn search_units_blocks_ineligible_and_enforces_ambiguous_key_quarantine() {
        let book = "检索门控书";
        let e1 = make_entry(
            book,
            1,
            "凯尔希",
            &["凯尔希"],
            "凯尔希正在庭院检阅古代典籍目录。",
            false,
            false,
        );
        let e2_disabled = make_entry(
            book,
            2,
            "禁区密钥",
            &["禁区密钥"],
            "禁区密钥绝密内容 INELIGIBLE_SEARCH_LEAK。",
            false,
            true,
        );
        let e3_ambiguous = make_entry(
            book,
            3,
            "孤风剑客",
            &["风"],
            "风是隐居青岚剑宗的无名剑客，绝技孤风断云剑 AMBIG_SEARCH_LEAK。",
            false,
            false,
        );
        let e4_valid = make_entry(
            book,
            4,
            "赤月圣典",
            &["赤月圣典"],
            "赤月圣典记载了泰拉古历纪年 VALID_SEARCH_HIT_4。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo
            .put_book(
                book,
                1,
                vec![e1, e2_disabled.clone(), e3_ambiguous, e4_valid],
            )
            .await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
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
            .unwrap();

        // Seed stale IR for disabled entry 2 so FTS returns it.
        compiler_repo
            .upsert_compiled_entry_bundle(CompiledEntryBundle {
                entry: CompiledEntryRecord {
                    book_name: book.to_string(),
                    uid: 2,
                    content_sha256: e2_disabled.content_sha256.clone(),
                    input_fingerprint: "fp-2".to_string(),
                    ir_version: WORLD_IR_VERSION,
                    role_kind: EntrySemanticRole::DeclarativeEntity,
                    audience: EntryAudience::Foreground,
                    compiler_mode: CompilerSourceMode::LocalHeuristic,
                    core_card: "禁区密钥".to_string(),
                    disambiguation_hints: Vec::new(),
                    guarded_external_predicate: None,
                    requires_runtime_eval: false,
                    compiled_at_ms: 1,
                },
                units: vec![CompiledUnit {
                    unit_id: format!("{book}#2#u00:core"),
                    book_name: book.to_string(),
                    uid: 2,
                    content_sha256: e2_disabled.content_sha256.clone(),
                    unit_kind: UnitKind::EntityFacet,
                    facet: "core".to_string(),
                    domain_slot: "entity:core".to_string(),
                    exclusive_group: String::new(),
                    title: "禁区密钥".to_string(),
                    compact_text: e2_disabled.content.clone(),
                    activation_condition: String::new(),
                    termination_condition: String::new(),
                    trigger_intents: vec!["禁区密钥".to_string()],
                    byte_start: 0,
                    byte_end: e2_disabled.content.len(),
                    token_count: estimate_tokens_fast(&e2_disabled.content),
                    requires_runtime_eval: false,
                }],
                triples: Vec::new(),
            })
            .await
            .unwrap();

        let u1 = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 1)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();
        let u4 = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 4)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();
        let u1_c = u1.clone();
        let u4_c = u4.clone();

        let mock_llm = ScriptedAgentLlmClient::new(move |step, req| match step {
            1 => ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "search_units": ["禁区密钥", "孤风断云剑", "赤月圣典"],
                    "read_unit_context": []
                }),
                130,
                28,
            ),
            2 => {
                let obs_section = last_followup_user_text(req);
                assert!(
                    !obs_section.is_empty(),
                    "Step 2 must contain tool observations in followup_messages"
                );
                assert!(
                    !obs_section.contains("INELIGIBLE_SEARCH_LEAK") && !obs_section.contains("#2#"),
                    "disabled entry must never appear in search observations:\n{obs_section}"
                );
                assert!(
                    !obs_section.contains("AMBIG_SEARCH_LEAK") && !obs_section.contains("#3#"),
                    "quarantined ambiguous entry must never appear in search observations:\n{obs_section}"
                );
                assert!(
                    obs_section.contains(&u4_c) && obs_section.contains("VALID_SEARCH_HIT_4"),
                    "valid specific entry must appear in search observations:\n{obs_section}"
                );
                ok_resp(
                    serde_json::json!({
                        "action": "finish",
                        "rejected_false_positives": [],
                        "selected_world_facts": [u1_c, u4_c],
                        "selected_characters": [],
                        "selected_skills": [],
                        "selected_references": [],
                        "need_verbatim_spans": [u4_c],
                        "lookup_queries": [],
                        "synthesized_craft_and_rules": null
                    }),
                    210,
                    45,
                )
            }
            other => panic!("unexpected step {other}"),
        });

        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "今天的风真大，我和凯尔希在庭院喝茶闲聊。".to_string(),
            token_budget: 2000,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 2,
            ..Default::default()
        };

        let result = service
            .plan_world_context(&req, Some(&mock_llm))
            .await
            .expect("search gate test succeeds");

        assert!(result.brief.text.contains("VALID_SEARCH_HIT_4"));
        assert!(!result.brief.text.contains("INELIGIBLE_SEARCH_LEAK"));
        assert!(!result.brief.text.contains("AMBIG_SEARCH_LEAK"));
        assert!(
            result
                .trace
                .diagnostics
                .iter()
                .any(|d| d.contains("ambiguous_key_quarantine_enforced")),
            "expected quarantine rejection diagnostic, got: {:?}",
            result.trace.diagnostics
        );
    }

    #[tokio::test]
    async fn step2_llm_error_and_malformed_json_gracefully_fall_back_to_local_plan() {
        let book = "降级容错书";
        let e1 = make_entry(
            book,
            1,
            "银月圣坛",
            &["银月圣坛"],
            "银月圣坛位于白塔之巅，编号 FALLBACK-ALTAR-1，由【白塔守夜人】世代看守。",
            false,
            false,
        );
        let e2 = make_entry(
            book,
            2,
            "白塔守夜人",
            &["白塔守夜人"],
            "白塔守夜人是隐居钟楼的古老护卫，掌管永熄秘火 FALLBACK-WATCHER-2。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo.put_book(book, 1, vec![e1, e2]).await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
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
            .unwrap();

        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "我登上银月圣坛仰望星空。".to_string(),
            token_budget: 2000,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 2,
            ..Default::default()
        };

        // Case A: Step 2 LLM returns Err.
        let err_llm = ScriptedAgentLlmClient::new(|step, _| match step {
            1 => ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "search_units": ["白塔守夜人"],
                    "read_unit_context": []
                }),
                100,
                25,
            ),
            _ => Err(ApplicationError::InternalError(
                "upstream timeout".to_string(),
            )),
        });
        let res_err = service
            .plan_world_context(&req, Some(&err_llm))
            .await
            .expect("LLM error must fall back cleanly");
        assert_eq!(res_err.trace.agent_steps_used, 2);
        assert!(res_err.brief.text.contains("FALLBACK-ALTAR-1"));
        assert!(
            res_err
                .trace
                .diagnostics
                .iter()
                .any(|d| d.contains("agent_llm_error"))
        );

        // Case B: Step 2 returns malformed JSON.
        let bad_json_llm = ScriptedAgentLlmClient::new(|step, _| match step {
            1 => ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "search_units": ["白塔守夜人"],
                    "read_unit_context": []
                }),
                100,
                25,
            ),
            _ => Ok(CompilerLlmResponse {
                text: "not valid json {{{{".to_string(),
                prompt_tokens: 150,
                completion_tokens: 12,
            }),
        });
        let res_bad = service
            .plan_world_context(&req, Some(&bad_json_llm))
            .await
            .expect("malformed JSON must fall back cleanly");
        assert_eq!(res_bad.trace.agent_steps_used, 2);
        assert!(res_bad.brief.text.contains("FALLBACK-ALTAR-1"));
        assert!(
            res_bad
                .trace
                .diagnostics
                .iter()
                .any(|d| d.contains("agent_parse_error"))
        );

        // Case C: Final step still emits tool_call with search_units -> executes bounded lookup
        // and falls back cleanly without crashing.
        let stubborn_tool_llm = ScriptedAgentLlmClient::new(|_, _| {
            ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "search_units": ["白塔守夜人"],
                    "read_unit_context": []
                }),
                100,
                25,
            )
        });
        let res_stubborn = service
            .plan_world_context(&req, Some(&stubborn_tool_llm))
            .await
            .expect("final-step tool_call must fall back cleanly");
        assert_eq!(res_stubborn.trace.agent_steps_used, 2);
        assert!(res_stubborn.brief.text.contains("FALLBACK-ALTAR-1"));
        assert!(
            res_stubborn
                .trace
                .diagnostics
                .iter()
                .any(|d| d.contains("agent_final_step_tool_call_fallback"))
        );
    }

    #[tokio::test]
    async fn read_unit_context_blocks_uncorroborated_ambiguous_unit_and_never_leaks_verbatim_to_next_step()
     {
        let char_book = "读取门控角色书";
        let sensory_book = "全域感官描写书";

        let valid_part_core =
            "阿米娅是罗德岛公开领导人，负责战略统筹与现场指挥，档案校验码 VALID-AMIYA-READ-101。\n";
        let valid_part_good_sib =
            "阿米娅随身携带黑色法杖与战术终端，装备校验码 SIBLING-ALLOWED-202。\n";
        let valid_part_bad_sib =
            "未经聚焦触发的感官描写附注，私有校验码 SIBLING-SENSORY-BLOCKED-303。";
        let valid_full_content =
            format!("{valid_part_core}{valid_part_good_sib}{valid_part_bad_sib}");

        let e_valid = make_entry(
            char_book,
            1,
            "阿米娅档案",
            &[],
            &valid_full_content,
            true,
            false,
        );

        let amb_matched_body = concat!(
            "苍岚山谷深处有一座荒废百年的古旧木屋，屋檐下垂挂着斑驳风铃，四周被青苔与松针覆盖，寻常旅人几乎不会留意此处小径。",
            "山谷终年云雾缭绕，溪流沿着青石缓缓流淌，远处断崖上生长着耐寒的野生冷杉与山茶，四季更迭皆寂静无声。",
            "石阶尽头立着一座风化的石碑，碑面刻满难以辨认的古老铭文与星象刻度，记录着数百年前隐世宗门的迁徙路线与守山戒律。",
            "藏经阁密室暗格里封存着失传禁术密卷 QUARANTINED-AMBIGUOUS-SECRET-991。"
        );
        let e_amb_matched = make_entry(
            char_book,
            2,
            "苍手道人",
            &["手"],
            amb_matched_body,
            false,
            false,
        );

        let amb_unmatched_body = concat!(
            "幽冥谷底的青铜钟楼沉睡在浓雾之中，钟身布满绿锈，每逢朔月之夜便会发出低沉共鸣，惊起崖壁栖息的夜鸦。",
            "古籍记载这座钟楼由上古匠师以玄铁铸造，内部机关环环相扣，用来镇守地脉深处涌动的炽热灵泉与古老契约。",
            "历经数百年风雨侵蚀，塔顶石瓦大多碎裂，只余孤零零的铁链在寒风里轻轻晃动，无人敢靠近半步。",
            "钟楼地宫暗门密码为 UNMATCHED-AMBIGUOUS-SECRET-992。"
        );
        let e_amb_unmatched = make_entry(
            char_book,
            3,
            "玄眼守望者",
            &["眼"],
            amb_unmatched_body,
            false,
            false,
        );

        let sensory_body = concat!(
            "通用五感氛围写作参考模块，要求在特定聚焦场景下细致刻画环境光线变化、空气温度层次、布料纹理细节与微弱环境回响。",
            "在描写空间纵深时应结合远近景交替、光影明暗过渡与材质触感对比，避免空洞抽象的形容词堆砌，保持克制而精准的笔触。",
            "当叙事节奏放缓时，可适当通过环境细节折射人物内心波动，让场景氛围与情绪张力自然融合而非生硬切入。",
            "内部私有感官口令 UNFOCUSED-SENSORY-SECRET-777。"
        );
        let e_sensory = make_entry(
            sensory_book,
            10,
            "五感氛围描写总纲",
            &["氛围"],
            sensory_body,
            true,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo
            .put_book(
                char_book,
                1,
                vec![e_valid.clone(), e_amb_matched, e_amb_unmatched],
            )
            .await;
        info_repo
            .put_book(sensory_book, 1, vec![e_sensory.clone()])
            .await;

        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
        let service = WorldCompilerService::new(info_repo, compiler_repo.clone());
        service
            .compile_books(
                &[char_book.to_string(), sensory_book.to_string()],
                &CompileBooksOptions {
                    force_recompile: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();

        // Replace entry 1's bundle with 3 deterministic units (1 admissible core + 1 admissible
        // sibling + 1 inadmissible sensory sibling) sharing the exact live content hash so we also
        // verify already-loaded inadmissible sibling units never leak in the sibling TOC.
        let p0_end = valid_part_core.len();
        let p1_start = p0_end;
        let p1_end = p1_start + valid_part_good_sib.len();
        let p2_start = p1_end;
        let p2_end = valid_full_content.len();

        let u_valid_core = format!("{char_book}#1#u00:core");
        let u_valid_good_sib = format!("{char_book}#1#u01:equipment");
        let u_valid_bad_sib = format!("{char_book}#1#u02:sensory_rule");
        compiler_repo
            .upsert_compiled_entry_bundle(CompiledEntryBundle {
                entry: CompiledEntryRecord {
                    book_name: char_book.to_string(),
                    uid: 1,
                    content_sha256: e_valid.content_sha256.clone(),
                    input_fingerprint: "fp-valid-1".to_string(),
                    ir_version: WORLD_IR_VERSION,
                    role_kind: EntrySemanticRole::DeclarativeEntity,
                    audience: EntryAudience::Foreground,
                    compiler_mode: CompilerSourceMode::LocalHeuristic,
                    core_card: "阿米娅档案".to_string(),
                    disambiguation_hints: vec!["罗德岛".to_string()],
                    guarded_external_predicate: None,
                    requires_runtime_eval: false,
                    compiled_at_ms: 1,
                },
                units: vec![
                    CompiledUnit {
                        unit_id: u_valid_core.clone(),
                        book_name: char_book.to_string(),
                        uid: 1,
                        content_sha256: e_valid.content_sha256.clone(),
                        unit_kind: UnitKind::EntityFacet,
                        facet: "core".to_string(),
                        domain_slot: "entity:core".to_string(),
                        exclusive_group: String::new(),
                        title: "阿米娅核心档案".to_string(),
                        compact_text: "阿米娅是罗德岛公开领导人。".to_string(),
                        activation_condition: String::new(),
                        termination_condition: String::new(),
                        trigger_intents: vec!["阿米娅".to_string()],
                        byte_start: 0,
                        byte_end: p0_end,
                        token_count: estimate_tokens_fast(valid_part_core),
                        requires_runtime_eval: false,
                    },
                    CompiledUnit {
                        unit_id: u_valid_good_sib.clone(),
                        book_name: char_book.to_string(),
                        uid: 1,
                        content_sha256: e_valid.content_sha256.clone(),
                        unit_kind: UnitKind::EntityFacet,
                        facet: "equipment".to_string(),
                        domain_slot: "entity:equipment".to_string(),
                        exclusive_group: String::new(),
                        title: "阿米娅装备清单".to_string(),
                        compact_text: "阿米娅随身携带黑色法杖与战术终端。".to_string(),
                        activation_condition: String::new(),
                        termination_condition: String::new(),
                        trigger_intents: vec!["装备".to_string()],
                        byte_start: p1_start,
                        byte_end: p1_end,
                        token_count: estimate_tokens_fast(valid_part_good_sib),
                        requires_runtime_eval: false,
                    },
                    CompiledUnit {
                        unit_id: u_valid_bad_sib.clone(),
                        book_name: char_book.to_string(),
                        uid: 1,
                        content_sha256: e_valid.content_sha256.clone(),
                        unit_kind: UnitKind::SkillDirective,
                        facet: "sensory_rule".to_string(),
                        domain_slot: "sensory_craft".to_string(),
                        exclusive_group: "skill:sensory_craft".to_string(),
                        title: "SIBLING-SENSORY-SECRET-TITLE-888".to_string(),
                        compact_text: "未经聚焦触发的感官描写附注。".to_string(),
                        activation_condition: String::new(),
                        termination_condition: String::new(),
                        trigger_intents: Vec::new(),
                        byte_start: p2_start,
                        byte_end: p2_end,
                        token_count: estimate_tokens_fast(valid_part_bad_sib),
                        requires_runtime_eval: false,
                    },
                ],
                triples: Vec::new(),
            })
            .await
            .unwrap();

        // Ensure the unfocused global sensory entry is compiled as a sensory skill directive.
        let u_sensory = format!("{sensory_book}#10#u00:sensory_rule");
        compiler_repo
            .upsert_compiled_entry_bundle(CompiledEntryBundle {
                entry: CompiledEntryRecord {
                    book_name: sensory_book.to_string(),
                    uid: 10,
                    content_sha256: e_sensory.content_sha256.clone(),
                    input_fingerprint: "fp-sensory-10".to_string(),
                    ir_version: WORLD_IR_VERSION,
                    role_kind: EntrySemanticRole::ProceduralSkill,
                    audience: EntryAudience::Foreground,
                    compiler_mode: CompilerSourceMode::LocalHeuristic,
                    core_card: "五感氛围描写总纲".to_string(),
                    disambiguation_hints: Vec::new(),
                    guarded_external_predicate: None,
                    requires_runtime_eval: false,
                    compiled_at_ms: 1,
                },
                units: vec![CompiledUnit {
                    unit_id: u_sensory.clone(),
                    book_name: sensory_book.to_string(),
                    uid: 10,
                    content_sha256: e_sensory.content_sha256.clone(),
                    unit_kind: UnitKind::SkillDirective,
                    facet: "sensory_rule".to_string(),
                    domain_slot: "sensory_craft".to_string(),
                    exclusive_group: "skill:sensory_craft".to_string(),
                    title: "五感氛围描写总纲".to_string(),
                    compact_text: "通用五感氛围写作参考模块。".to_string(),
                    activation_condition: String::new(),
                    termination_condition: String::new(),
                    trigger_intents: Vec::new(),
                    byte_start: 0,
                    byte_end: e_sensory.content.len(),
                    token_count: estimate_tokens_fast(&e_sensory.content),
                    requires_runtime_eval: false,
                }],
                triples: Vec::new(),
            })
            .await
            .unwrap();

        let u_amb_matched = compiler_repo
            .list_compiled_units_for_entries(&[(char_book.to_string(), 2)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();
        let u_amb_unmatched = compiler_repo
            .list_compiled_units_for_entries(&[(char_book.to_string(), 3)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();

        let u_valid_core_c = u_valid_core.clone();
        let u_valid_good_sib_c = u_valid_good_sib.clone();
        let u_valid_bad_sib_c = u_valid_bad_sib.clone();
        let u_amb_matched_c = u_amb_matched.clone();
        let u_amb_unmatched_c = u_amb_unmatched.clone();
        let u_sensory_c = u_sensory.clone();

        let mock_llm = ScriptedAgentLlmClient::new(move |step, req| match step {
            1 => {
                assert!(
                    req.user_prompt.contains(&u_amb_matched_c),
                    "matched ambiguous unit must be present in Step 1 candidate slate; prompt:\n{}",
                    req.user_prompt
                );
                assert!(
                    !req.user_prompt.contains("QUARANTINED-AMBIGUOUS-SECRET-991")
                        && !req.user_prompt.contains("UNMATCHED-AMBIGUOUS-SECRET-992")
                        && !req.user_prompt.contains("UNFOCUSED-SENSORY-SECRET-777"),
                    "Step 1 prompt must not already contain verbatim secrets:\n{}",
                    req.user_prompt
                );
                ok_resp(
                    serde_json::json!({
                        "action": "tool_call",
                        "read_unit_context": [
                            u_amb_matched_c,
                            u_amb_unmatched_c,
                            u_sensory_c,
                            u_valid_core_c
                        ],
                        "search_units": []
                    }),
                    160,
                    32,
                )
            }
            2 => {
                let obs_section = last_followup_user_text(req);
                for secret in [
                    "QUARANTINED-AMBIGUOUS-SECRET-991",
                    "UNMATCHED-AMBIGUOUS-SECRET-992",
                    "UNFOCUSED-SENSORY-SECRET-777",
                    "SIBLING-SENSORY-BLOCKED-303",
                ] {
                    assert!(
                        !req.user_prompt.contains(secret)
                            && !req.system_prompt.contains(secret)
                            && !obs_section.contains(secret),
                        "Step 2 prompt leaked quarantined/inadmissible secret {secret}!\nUSER:\n{}\nSYSTEM:\n{}\nOBS:\n{obs_section}",
                        req.user_prompt,
                        req.system_prompt
                    );
                }
                for blocked_id in [&u_amb_matched_c, &u_amb_unmatched_c, &u_sensory_c] {
                    let read_header = format!("READ_UNIT {blocked_id}");
                    assert!(
                        !req.user_prompt.contains(&read_header)
                            && !req.system_prompt.contains(&read_header)
                            && !obs_section.contains(&read_header),
                        "Step 2 prompt must not include {read_header}:\n{obs_section}"
                    );
                }

                assert!(
                    obs_section.contains(&format!("READ_UNIT {u_valid_core_c}"))
                        && obs_section.contains("VALID-AMIYA-READ-101"),
                    "Step 2 must include verbatim read for valid unit:\n{obs_section}"
                );
                assert!(
                    obs_section.contains(&u_valid_good_sib_c),
                    "Step 2 sibling TOC must still list admissible sibling:\n{obs_section}"
                );
                assert!(
                    !obs_section.contains(&u_valid_bad_sib_c)
                        && !obs_section.contains("SIBLING-SENSORY-SECRET-TITLE-888"),
                    "Step 2 sibling TOC must never leak inadmissible sibling ID or title:\n{obs_section}"
                );
                assert!(
                    !obs_section.contains(&u_amb_matched_c)
                        && !obs_section.contains(&u_amb_unmatched_c)
                        && !obs_section.contains(&u_sensory_c),
                    "Step 2 tool observations must not mention blocked units:\n{obs_section}"
                );

                ok_resp(
                    serde_json::json!({
                        "action": "finish",
                        "rejected_false_positives": [u_amb_matched_c],
                        "selected_world_facts": [u_valid_core_c],
                        "selected_characters": [],
                        "selected_skills": [],
                        "selected_references": [],
                        "need_verbatim_spans": [u_valid_core_c],
                        "lookup_queries": [],
                        "synthesized_craft_and_rules": null
                    }),
                    220,
                    48,
                )
            }
            other => panic!("unexpected step {other}"),
        });

        let req = PlannedWorldContextRequest {
            scoped_books: vec![
                (WorldBookScope::Character, char_book.to_string()),
                (WorldBookScope::Global, sensory_book.to_string()),
            ],
            user_input: "我伸手将作战报告递给阿米娅，请她核对今天的行动安排。".to_string(),
            token_budget: 2500,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 2,
            ..Default::default()
        };

        let result = service
            .plan_world_context(&req, Some(&mock_llm))
            .await
            .expect("agent plan succeeds while blocking inadmissible reads");

        assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 2);
        assert!(
            result.trace.diagnostics.iter().any(|d| {
                d.contains("agent read_unit_context inadmissible_blocked:")
                    && d.contains(&u_amb_matched)
                    && d.contains("ambiguous_key_quarantine_enforced")
            }),
            "expected inadmissible_blocked diagnostic for matched ambiguous unit, got: {:?}",
            result.trace.diagnostics
        );
        assert!(
            result.trace.diagnostics.iter().any(|d| {
                d.contains("agent read_unit_context inadmissible_blocked:")
                    && d.contains(&u_amb_unmatched)
                    && d.contains("ambiguous_key_quarantine_enforced")
            }),
            "expected inadmissible_blocked diagnostic for unmatched ambiguous-only unit, got: {:?}",
            result.trace.diagnostics
        );
        assert!(
            result.trace.diagnostics.iter().any(|d| {
                d.contains("agent read_unit_context inadmissible_blocked:")
                    && d.contains(&u_sensory)
                    && d.contains("sensory_craft_gate_enforced")
            }),
            "expected inadmissible_blocked diagnostic for unfocused global sensory skill, got: {:?}",
            result.trace.diagnostics
        );
        assert!(result.brief.text.contains("VALID-AMIYA-READ-101"));
        assert!(
            !result
                .brief
                .text
                .contains("QUARANTINED-AMBIGUOUS-SECRET-991")
        );
        assert!(!result.brief.text.contains("UNMATCHED-AMBIGUOUS-SECRET-992"));
        assert!(!result.brief.text.contains("UNFOCUSED-SENSORY-SECRET-777"));
        assert!(!result.brief.text.contains("SIBLING-SENSORY-BLOCKED-303"));
    }

    struct SlowToolWorldCompilerRepo {
        inner: Arc<StubWorldCompilerRepo>,
        search_delay: Duration,
        search_delay_armed: Arc<AtomicBool>,
        read_siblings_delay: Duration,
        read_siblings_delay_armed: Arc<AtomicBool>,
        fail_entry_lookup: Arc<AtomicBool>,
    }

    #[async_trait]
    impl WorldCompilerRepository for SlowToolWorldCompilerRepo {
        async fn list_compiled_entries(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
            self.inner.list_compiled_entries(book_names).await
        }
        async fn list_compiled_units(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledUnit>, DomainError> {
            self.inner.list_compiled_units(book_names).await
        }
        async fn get_compiled_unit(
            &self,
            unit_id: &str,
        ) -> Result<Option<CompiledUnit>, DomainError> {
            self.inner.get_compiled_unit(unit_id).await
        }
        async fn list_compiled_triples(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledTriple>, DomainError> {
            self.inner.list_compiled_triples(book_names).await
        }
        async fn list_book_manifests(
            &self,
            book_names: &[String],
        ) -> Result<Vec<CompiledBookManifest>, DomainError> {
            self.inner.list_book_manifests(book_names).await
        }
        async fn upsert_compiled_entry_bundle(
            &self,
            bundle: CompiledEntryBundle,
        ) -> Result<(), DomainError> {
            self.inner.upsert_compiled_entry_bundle(bundle).await
        }
        async fn upsert_compiled_book_bundles(
            &self,
            bundles: Vec<CompiledEntryBundle>,
            manifest: Option<CompiledBookManifest>,
        ) -> Result<(), DomainError> {
            self.inner
                .upsert_compiled_book_bundles(bundles, manifest)
                .await
        }
        async fn prune_stale_book_ir(
            &self,
            book_name: &str,
            live_entries: &[(i64, String)],
        ) -> Result<usize, DomainError> {
            self.inner
                .prune_stale_book_ir(book_name, live_entries)
                .await
        }
        async fn publish_compiled_book_snapshot(
            &self,
            book_name: &str,
            expected_book_revision: Option<i64>,
            live_entries: &[(i64, String)],
            bundles: Vec<CompiledEntryBundle>,
            manifest: BookManifestUpdate,
        ) -> Result<usize, DomainError> {
            self.inner
                .publish_compiled_book_snapshot(
                    book_name,
                    expected_book_revision,
                    live_entries,
                    bundles,
                    manifest,
                )
                .await
        }
        async fn delete_book_ir(&self, book_name: &str) -> Result<(), DomainError> {
            self.inner.delete_book_ir(book_name).await
        }
        async fn search_units_fts(
            &self,
            query: &str,
            book_names: &[String],
            limit: usize,
        ) -> Result<Vec<CompiledUnitFtsHit>, DomainError> {
            if self.search_delay_armed.swap(false, Ordering::SeqCst) {
                tokio::time::sleep(self.search_delay).await;
            }
            self.inner.search_units_fts(query, book_names, limit).await
        }
        async fn list_compiled_units_for_entries(
            &self,
            keys: &[(String, i64)],
        ) -> Result<Vec<CompiledUnit>, DomainError> {
            if self.read_siblings_delay_armed.swap(false, Ordering::SeqCst) {
                tokio::time::sleep(self.read_siblings_delay).await;
            }
            self.inner.list_compiled_units_for_entries(keys).await
        }
        async fn list_compiled_entries_for_keys(
            &self,
            keys: &[(String, i64)],
        ) -> Result<Vec<CompiledEntryRecord>, DomainError> {
            if self.fail_entry_lookup.load(Ordering::SeqCst) {
                return Err(DomainError::InternalError(
                    "simulated catalog metadata db error".to_string(),
                ));
            }
            self.inner.list_compiled_entries_for_keys(keys).await
        }
    }

    #[tokio::test]
    async fn large_corpus_zero_hit_catalog_fail_closed_excludes_non_foreground_and_caps_oversized_first_title()
     {
        let book = "大型秘库";
        let oversized_title = format!("超长前置标题{}", "甲".repeat(2_494));
        assert_eq!(oversized_title.chars().count(), 2_500);

        let mut entries = Vec::with_capacity(262);
        // `uid = 0` sorts first and carries a 2,500-char title to verify hard per-title & total cap.
        entries.push(make_entry(
            book,
            0,
            &oversized_title,
            &["绝密超大键零"],
            "这是一个无交集的超长标题条目正文内容。",
            false,
            false,
        ));
        // `uid = 1` valid foreground entry that MUST appear in the L0 catalog.
        entries.push(make_entry(
            book,
            1,
            "星辰观星台",
            &["星辰观星台"],
            "星辰观星台坐落于北方雪峰之巅，收藏着古老星图。",
            false,
            false,
        ));
        // `uid = 2..=6` restricted / stale entries with ordinary titles that MUST be excluded.
        entries.push(make_entry(
            book,
            2,
            "隐秘素材资产组件",
            &["隐秘素材资产组件"],
            "普通外观的素材组件正文内容。",
            false,
            false,
        ));
        entries.push(make_entry(
            book,
            3,
            "受保护外部谓词条目",
            &["受保护外部谓词条目"],
            "普通外观的受保护谓词条目正文内容。",
            false,
            false,
        ));
        entries.push(make_entry(
            book,
            4,
            "后台状态更新器条目",
            &["后台状态更新器条目"],
            "普通外观的后台状态更新条目正文内容。",
            false,
            false,
        ));
        entries.push(make_entry(
            book,
            5,
            "系统内部专用条目",
            &["系统内部专用条目"],
            "普通外观的系统内部条目正文内容。",
            false,
            false,
        ));
        entries.push(make_entry(
            book,
            6,
            "过期哈希待重编条目",
            &["过期哈希待重编条目"],
            "普通外观的过期哈希条目正文内容。",
            false,
            false,
        ));
        // Fill past `COARSE_PREFILTER_UNIT_THRESHOLD` (250) so `use_coarse_prefilter == true`.
        for uid in 7..=260 {
            entries.push(make_entry(
                book,
                uid,
                &format!("远古地志卷{uid:03}"),
                &[&format!("地志专属词{uid:03}")],
                &format!("远古地志卷{uid:03}记录了偏远山谷的地形与物产。"),
                false,
                false,
            ));
        }
        // One pinned constant `turn_contract` keeps the large-corpus coarse retrieval state alive
        // while leaving `non_pinned` empty so `ZeroHitRescue` wakes with `use_coarse_prefilter == true`
        // and `uid = 0..=260` absent from `state.fg_entries`.
        entries.push(make_entry(
            book,
            999,
            "常驻回合契约",
            &[],
            "每回合叙事保持严谨连贯。",
            true,
            false,
        ));

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo.put_book(book, 1, entries.clone()).await;
        let inner_compiler_repo = Arc::new(StubWorldCompilerRepo::default());
        let fail_entry_lookup = Arc::new(AtomicBool::new(false));
        let compiler_repo = Arc::new(SlowToolWorldCompilerRepo {
            inner: inner_compiler_repo.clone(),
            search_delay: Duration::ZERO,
            search_delay_armed: Arc::new(AtomicBool::new(false)),
            read_siblings_delay: Duration::ZERO,
            read_siblings_delay_armed: Arc::new(AtomicBool::new(false)),
            fail_entry_lookup: fail_entry_lookup.clone(),
        });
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
            .unwrap();

        let contract_live = entries.iter().find(|e| e.uid == 999).unwrap();
        inner_compiler_repo
            .upsert_compiled_entry_bundle(CompiledEntryBundle {
                entry: CompiledEntryRecord {
                    book_name: book.to_string(),
                    uid: 999,
                    content_sha256: contract_live.content_sha256.clone(),
                    input_fingerprint: "fp-contract-999".to_string(),
                    ir_version: WORLD_IR_VERSION,
                    role_kind: EntrySemanticRole::ProceduralSkill,
                    audience: EntryAudience::Foreground,
                    compiler_mode: CompilerSourceMode::LocalHeuristic,
                    core_card: contract_live.comment.clone(),
                    disambiguation_hints: Vec::new(),
                    guarded_external_predicate: None,
                    requires_runtime_eval: false,
                    compiled_at_ms: 1,
                },
                units: vec![CompiledUnit {
                    unit_id: format!("{book}#999#u00:turn_contract"),
                    book_name: book.to_string(),
                    uid: 999,
                    content_sha256: contract_live.content_sha256.clone(),
                    unit_kind: UnitKind::SkillDirective,
                    facet: "turn_contract".to_string(),
                    domain_slot: "turn_contract".to_string(),
                    exclusive_group: String::new(),
                    title: contract_live.comment.clone(),
                    compact_text: contract_live.content.clone(),
                    activation_condition: String::new(),
                    termination_condition: String::new(),
                    trigger_intents: Vec::new(),
                    byte_start: 0,
                    byte_end: contract_live.content.len(),
                    token_count: estimate_tokens_fast(&contract_live.content),
                    requires_runtime_eval: false,
                }],
                triples: Vec::new(),
            })
            .await
            .unwrap();

        // Overwrite `uid = 2..=6` compiled metadata to exercise every fail-closed gate while
        // keeping `WORLD_IR_VERSION` and entry counts warm (no automatic recompilation).
        struct RestrictedOverride {
            uid: i64,
            role_kind: EntrySemanticRole,
            audience: EntryAudience,
            guarded_external_predicate: Option<&'static str>,
            override_sha: Option<&'static str>,
        }
        let restricted_overrides = [
            RestrictedOverride {
                uid: 2,
                role_kind: EntrySemanticRole::AssetComponent,
                audience: EntryAudience::Foreground,
                guarded_external_predicate: None,
                override_sha: None,
            },
            RestrictedOverride {
                uid: 3,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                guarded_external_predicate: Some("getvar('secret_flag') == 1"),
                override_sha: None,
            },
            RestrictedOverride {
                uid: 4,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::BackgroundUpdaterOnly,
                guarded_external_predicate: None,
                override_sha: None,
            },
            RestrictedOverride {
                uid: 5,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::SystemOnly,
                guarded_external_predicate: None,
                override_sha: None,
            },
            RestrictedOverride {
                uid: 6,
                role_kind: EntrySemanticRole::DeclarativeEntity,
                audience: EntryAudience::Foreground,
                guarded_external_predicate: None,
                override_sha: Some("stale-content-sha256-mismatch"),
            },
        ];
        for item in restricted_overrides {
            let live = entries.iter().find(|e| e.uid == item.uid).unwrap();
            let sha = item
                .override_sha
                .map(str::to_string)
                .unwrap_or_else(|| live.content_sha256.clone());
            compiler_repo
                .upsert_compiled_entry_bundle(CompiledEntryBundle {
                    entry: CompiledEntryRecord {
                        book_name: book.to_string(),
                        uid: item.uid,
                        content_sha256: sha.clone(),
                        input_fingerprint: format!("fp-restricted-{}", item.uid),
                        ir_version: WORLD_IR_VERSION,
                        role_kind: item.role_kind,
                        audience: item.audience,
                        compiler_mode: CompilerSourceMode::LocalHeuristic,
                        core_card: live.comment.clone(),
                        disambiguation_hints: Vec::new(),
                        guarded_external_predicate: item
                            .guarded_external_predicate
                            .map(str::to_string),
                        requires_runtime_eval: false,
                        compiled_at_ms: 1,
                    },
                    units: vec![CompiledUnit {
                        unit_id: format!("{book}#{}#u00:core", item.uid),
                        book_name: book.to_string(),
                        uid: item.uid,
                        content_sha256: sha,
                        unit_kind: UnitKind::EntityFacet,
                        facet: "core".to_string(),
                        domain_slot: "entity:core".to_string(),
                        exclusive_group: String::new(),
                        title: live.comment.clone(),
                        compact_text: live.content.clone(),
                        activation_condition: String::new(),
                        termination_condition: String::new(),
                        trigger_intents: Vec::new(),
                        byte_start: 0,
                        byte_end: live.content.len(),
                        token_count: estimate_tokens_fast(&live.content),
                        requires_runtime_eval: false,
                    }],
                    triples: Vec::new(),
                })
                .await
                .unwrap();
        }

        let oversized_clone = oversized_title.clone();
        let mock_llm = ScriptedAgentLlmClient::new(move |step, req| {
            assert_eq!(step, 1);
            let catalog_idx = req
                .user_prompt
                .find("CATALOG (")
                .expect("zero-hit Step 1 user_prompt must contain L0 CATALOG section");
            let catalog_section = &req.user_prompt[catalog_idx..];
            assert!(
                catalog_section.chars().count() <= super::MAX_ZERO_HIT_CATALOG_CHARS,
                "CATALOG section exceeded hard char cap: {} > {}\n{catalog_section}",
                catalog_section.chars().count(),
                super::MAX_ZERO_HIT_CATALOG_CHARS
            );
            for forbidden in [
                "隐秘素材资产组件",
                "受保护外部谓词条目",
                "后台状态更新器条目",
                "系统内部专用条目",
                "过期哈希待重编条目",
                oversized_clone.as_str(),
            ] {
                assert!(
                    !req.user_prompt.contains(forbidden),
                    "Step 1 user_prompt must not leak restricted or unclipped title `{forbidden}`:\n{}",
                    req.user_prompt
                );
            }
            assert!(
                catalog_section.contains("星辰观星台"),
                "Step 1 L0 catalog must include verified foreground entry `星辰观星台`:\n{catalog_section}"
            );
            assert!(
                catalog_section.contains("超长前置标题"),
                "Step 1 L0 catalog should retain clipped prefix of oversized valid foreground title:\n{catalog_section}"
            );
            ok_resp(
                serde_json::json!({
                    "action": "finish",
                    "rejected_false_positives": [],
                    "selected_world_facts": [],
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": [],
                    "lookup_queries": [],
                    "synthesized_craft_and_rules": null
                }),
                180,
                35,
            )
        });

        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "今晚寒风凛冽，我想起那些尘封许久的神秘旧事。".to_string(),
            token_budget: 2000,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            ..Default::default()
        };

        // Prove the large-corpus coarse prefilter path is genuinely active and `uid = 1..=6`
        // are NOT pre-populated in `state.fg_entries`.
        let book_names = ordered_unique_book_names(&req.scoped_books);
        let book_scope_by_name = build_book_scope_by_name(&req.scoped_books);
        let query_signals = build_query_signals(&req);
        let mut inspect_trace = WorldCompilerTurnTrace::default();
        let state = retrieve_and_score_candidates(
            &service,
            &req,
            &book_names,
            &book_scope_by_name,
            &query_signals,
            2000,
            &mut inspect_trace,
        )
        .await
        .unwrap()
        .expect("large-corpus zero-hit state must be produced");
        assert!(
            state.use_coarse_prefilter,
            "expected > 250 entries to activate use_coarse_prefilter"
        );
        for uid in 0..=6 {
            assert!(
                !state.fg_entries.contains_key(&(book.to_string(), uid)),
                "uid={uid} must not be preloaded in state.fg_entries on coarse zero-hit path"
            );
        }

        // Verify DB-error fail-closed: when metadata lookup fails, unverified headers are excluded.
        fail_entry_lookup.store(true, Ordering::SeqCst);
        let mut err_diags = Vec::new();
        let err_catalog = super::build_zero_hit_rescue_catalog(
            &service,
            &state,
            &book_scope_by_name,
            &mut err_diags,
        )
        .await;
        fail_entry_lookup.store(false, Ordering::SeqCst);
        assert!(
            err_diags
                .iter()
                .any(|d| d.contains("zero_hit_catalog_metadata_error")),
            "expected sanitized DB-error diagnostic, got: {err_diags:?}"
        );
        for unverified in [
            "星辰观星台",
            "隐秘素材资产组件",
            "受保护外部谓词条目",
            "后台状态更新器条目",
            "系统内部专用条目",
        ] {
            assert!(
                !err_catalog.contains(unverified),
                "DB error must fail closed and exclude unverified header `{unverified}`:\n{err_catalog}"
            );
        }

        let result = service
            .plan_world_context(&req, Some(&mock_llm))
            .await
            .expect("large-corpus zero-hit rescue succeeds fail-closed");

        assert_eq!(
            mock_llm.call_count.load(Ordering::SeqCst),
            1,
            "large corpus zero-hit trace: {:?}",
            result.trace
        );
        assert!(result.trace.agent_zero_hit_rescue);
    }

    #[tokio::test]
    async fn hard_cumulative_token_budget_enforces_step1_dynamic_cap_finish_overshoot_and_missing_usage()
     {
        let book = "硬预算测试书";
        let e1 = make_entry(
            book,
            1,
            "银月圣坛",
            &["银月圣坛"],
            "银月圣坛位于白塔之巅，编号 HARD-BUDGET-1，由【白塔守夜人】看守。",
            false,
            false,
        );
        let e2 = make_entry(
            book,
            2,
            "白塔守夜人",
            &["白塔守夜人"],
            "白塔守夜人是隐居钟楼的古老护卫，掌管永熄秘火 HARD-BUDGET-2。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo.put_book(book, 1, vec![e1, e2]).await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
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
            .unwrap();

        let u1 = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 1)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();

        let base_req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "我登上银月圣坛仰望星空。".to_string(),
            token_budget: 2500,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            agent_max_total_tokens: 2_000,
            ..Default::default()
        };

        // Case A: Step 1 estimated input + MIN_AGENT_COMPLETION_RESERVE (256) > max_total_tokens ->
        // 0 LLM calls, agent_budget_capped == true, agent_skip_reason == agent_token_budget_exhausted.
        let never_called_llm = ScriptedAgentLlmClient::new(|step, _| {
            panic!(
                "Step 1 pre-send admission must block oversized prompt before call (got step {step})"
            )
        });
        let req_case_a = PlannedWorldContextRequest {
            user_input: format!(
                "我登上银月圣坛仰望星空，并复述这段漫长祷文：{}",
                "星尘漫卷潮汐微鸣长河清风拂过云海彼端。".repeat(60)
            ),
            ..base_req.clone()
        };
        let res_a = service
            .plan_world_context(&req_case_a, Some(&never_called_llm))
            .await
            .expect("Case A falls back locally with 0 LLM calls");
        assert_eq!(never_called_llm.call_count.load(Ordering::SeqCst), 0);
        assert_eq!(res_a.trace.agent_steps_used, 0);
        assert!(
            res_a.trace.agent_budget_capped,
            "Case A trace: {:?}",
            res_a.trace
        );
        assert_eq!(
            res_a.trace.agent_skip_reason.as_deref(),
            Some("agent_token_budget_exhausted")
        );
        assert!(res_a.brief.text.contains("HARD-BUDGET-1"));

        // Also verify the 1-pass Reconstructor path enforces the same Step 1 pre-send token cap.
        let req_case_a_1pass = PlannedWorldContextRequest {
            adaptive_retrieval_agent_enabled: false,
            ..req_case_a
        };
        let res_a_1pass = service
            .plan_world_context(&req_case_a_1pass, Some(&never_called_llm))
            .await
            .expect("Case A (1-pass) falls back locally with 0 LLM calls");
        assert_eq!(never_called_llm.call_count.load(Ordering::SeqCst), 0);
        assert_eq!(res_a_1pass.trace.agent_steps_used, 0);
        assert!(res_a_1pass.trace.agent_budget_capped);
        assert_eq!(
            res_a_1pass.trace.agent_skip_reason.as_deref(),
            Some("agent_token_budget_exhausted")
        );
        assert!(res_a_1pass.brief.text.contains("HARD-BUDGET-1"));

        // Case B: Tight budget -> Step 1 succeeds with dynamically shrunk `max_tokens < RECONSTRUCTOR_MAX_TOKENS`,
        // then Step 2's full prefix + followup would exceed remaining budget -> Step 2 is NOT sent.
        let observed_step1_max_tokens = Arc::new(AtomicUsize::new(0));
        let observed_clone = observed_step1_max_tokens.clone();
        let case_b_llm = ScriptedAgentLlmClient::new(move |step, req| {
            assert_eq!(step, 1, "pre-send admission must block Step 2 LLM call");
            observed_clone.store(req.max_tokens as usize, Ordering::SeqCst);
            ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "search_units": ["白塔守夜人"],
                    "read_unit_context": []
                }),
                900,
                120,
            )
        });
        let res_b = service
            .plan_world_context(&base_req, Some(&case_b_llm))
            .await
            .expect("Case B dynamically shrinks Step 1 max_tokens and caps before Step 2");
        assert_eq!(case_b_llm.call_count.load(Ordering::SeqCst), 1);
        let step1_max = observed_step1_max_tokens.load(Ordering::SeqCst) as u32;
        assert!(
            step1_max < super::RECONSTRUCTOR_MAX_TOKENS
                && step1_max >= super::MIN_AGENT_COMPLETION_RESERVE as u32,
            "expected Step 1 max_tokens in [256, {}), got {step1_max}",
            super::RECONSTRUCTOR_MAX_TOKENS
        );
        assert!(res_b.trace.agent_budget_capped);
        assert_eq!(
            res_b.trace.agent_skip_reason.as_deref(),
            Some("agent_token_budget_exhausted")
        );
        assert!(res_b.brief.text.contains("HARD-BUDGET-1"));
        assert!(res_b.brief.text.contains("HARD-BUDGET-2"));

        // Case C: Upstream returns `Finish` whose reported usage pushes consumed > max_total_tokens ->
        // `agent_budget_capped == true` is recorded while still honoring the valid paid Finish plan.
        let u1_c = u1.clone();
        let case_c_llm = ScriptedAgentLlmClient::new(move |step, _| {
            assert_eq!(step, 1);
            ok_resp(
                serde_json::json!({
                    "action": "finish",
                    "rejected_false_positives": [],
                    "selected_world_facts": [u1_c],
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": [u1_c],
                    "lookup_queries": [],
                    "synthesized_craft_and_rules": null
                }),
                1_850,
                350,
            )
        });
        let res_c = service
            .plan_world_context(&base_req, Some(&case_c_llm))
            .await
            .expect("Case C records overshoot on Finish while returning valid plan");
        assert_eq!(case_c_llm.call_count.load(Ordering::SeqCst), 1);
        assert!(res_c.trace.agent_budget_capped);
        assert!(
            res_c
                .trace
                .diagnostics
                .iter()
                .any(|d| d.contains("agent_token_budget_exceeded")),
            "expected agent_token_budget_exceeded diagnostic, got: {:?}",
            res_c.trace.diagnostics
        );
        assert!(res_c.brief.text.contains("HARD-BUDGET-1"));

        // Case D: Upstream omits usage (`prompt_tokens = 0, completion_tokens = 0`) ->
        // conservative fast estimation still accounts non-zero tokens and enforces the cap on Step 2.
        let case_d_llm = ScriptedAgentLlmClient::new(|step, _| {
            assert_eq!(
                step, 1,
                "missing-usage conservative accounting must block Step 2 LLM call"
            );
            ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "search_units": ["白塔守夜人"],
                    "read_unit_context": []
                }),
                0,
                0,
            )
        });
        let res_d = service
            .plan_world_context(&base_req, Some(&case_d_llm))
            .await
            .expect("Case D conservatively estimates missing usage and caps before Step 2");
        assert_eq!(case_d_llm.call_count.load(Ordering::SeqCst), 1);
        assert!(res_d.trace.reconstructor_prompt_tokens > 0);
        assert!(res_d.trace.reconstructor_completion_tokens > 0);
        assert!(res_d.trace.agent_budget_capped);
        assert_eq!(
            res_d.trace.agent_skip_reason.as_deref(),
            Some("agent_token_budget_exhausted")
        );
        assert!(res_d.brief.text.contains("HARD-BUDGET-1"));
        assert!(res_d.brief.text.contains("HARD-BUDGET-2"));
    }

    #[tokio::test(start_paused = true)]
    async fn hard_wall_clock_deadline_aborts_slow_tool_execution_and_falls_back_locally() {
        let book = "工具超时测试书";
        let e1 = make_entry(
            book,
            1,
            "银月圣坛",
            &["银月圣坛"],
            "银月圣坛位于白塔之巅，编号 TIMEOUT-ALTAR-1，由【白塔守夜人】看守。",
            false,
            false,
        );
        let e2 = make_entry(
            book,
            2,
            "白塔守夜人",
            &["白塔守夜人"],
            "白塔守夜人是隐居钟楼的古老护卫，掌管永熄秘火 TIMEOUT-WATCHER-2。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo.put_book(book, 1, vec![e1, e2]).await;
        let inner_compiler_repo = Arc::new(StubWorldCompilerRepo::default());
        let search_delay_armed = Arc::new(AtomicBool::new(false));
        let read_siblings_delay_armed = Arc::new(AtomicBool::new(false));
        let slow_compiler_repo = Arc::new(SlowToolWorldCompilerRepo {
            inner: inner_compiler_repo.clone(),
            search_delay: Duration::from_millis(4_000),
            search_delay_armed: search_delay_armed.clone(),
            read_siblings_delay: Duration::from_millis(4_000),
            read_siblings_delay_armed: read_siblings_delay_armed.clone(),
            fail_entry_lookup: Arc::new(AtomicBool::new(false)),
        });

        let service = WorldCompilerService::new(info_repo, slow_compiler_repo);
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
            .unwrap();

        let u1 = inner_compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 1)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();

        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "我登上银月圣坛仰望星空。".to_string(),
            token_budget: 2500,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            agent_timeout_ms: 2_000,
            ..Default::default()
        };

        // Subcase 1: Fast LLM (<10ms) emits `search_units`, while `search_units_fts` sleeps 4,000ms.
        let arm_search = search_delay_armed.clone();
        let search_tool_llm = ScriptedAgentLlmClient::new(move |step, _| {
            assert_eq!(step, 1);
            arm_search.store(true, Ordering::SeqCst);
            ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "search_units": ["白塔守夜人"],
                    "read_unit_context": []
                }),
                140,
                30,
            )
        });
        let start_search = tokio::time::Instant::now();
        let res_search = service
            .plan_world_context(&req, Some(&search_tool_llm))
            .await
            .expect("slow search_units must abort at deadline and fall back locally");
        let elapsed_search = start_search.elapsed();
        assert!(
            elapsed_search < Duration::from_millis(3_000),
            "expected slow search_units to abort near 2,000ms deadline, got {elapsed_search:?}"
        );
        assert_eq!(search_tool_llm.call_count.load(Ordering::SeqCst), 1);
        assert!(res_search.trace.agent_budget_capped);
        assert_eq!(
            res_search.trace.agent_skip_reason.as_deref(),
            Some("agent_timeout")
        );
        assert!(
            res_search
                .trace
                .diagnostics
                .iter()
                .any(|d| d.contains("agent_tool_timeout")),
            "expected agent_tool_timeout diagnostic, got: {:?}",
            res_search.trace.diagnostics
        );
        assert!(res_search.brief.text.contains("TIMEOUT-ALTAR-1"));

        // Subcase 2: Fast LLM (<10ms) emits `read_unit_context`, while sibling repo lookup sleeps 4,000ms.
        let arm_read = read_siblings_delay_armed.clone();
        let u1_c = u1.clone();
        let read_tool_llm = ScriptedAgentLlmClient::new(move |step, _| {
            assert_eq!(step, 1);
            arm_read.store(true, Ordering::SeqCst);
            ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "search_units": [],
                    "read_unit_context": [u1_c]
                }),
                140,
                30,
            )
        });
        let start_read = tokio::time::Instant::now();
        let res_read = service
            .plan_world_context(&req, Some(&read_tool_llm))
            .await
            .expect("slow read_unit_context must abort at deadline and fall back locally");
        let elapsed_read = start_read.elapsed();
        assert!(
            elapsed_read < Duration::from_millis(3_000),
            "expected slow read_unit_context to abort near 2,000ms deadline, got {elapsed_read:?}"
        );
        assert_eq!(read_tool_llm.call_count.load(Ordering::SeqCst), 1);
        assert!(res_read.trace.agent_budget_capped);
        assert_eq!(
            res_read.trace.agent_skip_reason.as_deref(),
            Some("agent_timeout")
        );
        assert!(
            res_read
                .trace
                .diagnostics
                .iter()
                .any(|d| d.contains("agent_tool_timeout")),
            "expected agent_tool_timeout diagnostic, got: {:?}",
            res_read.trace.diagnostics
        );
        assert!(res_read.brief.text.contains("TIMEOUT-ALTAR-1"));
    }

    #[tokio::test]
    async fn sufficiency_gate_does_not_skip_when_source_comment_mentions_unrecalled_target() {
        let book = "标题跨引用门控书";
        let altar_entry = make_entry(
            book,
            1,
            "祭坛使用说明（参见【白塔守夜人】）",
            &["祭坛"],
            "祭坛位于白塔顶层，启动仪式前必须先向【白塔守夜人】报备，校验码 ALTAR-CROSSREF-1。",
            false,
            false,
        );
        let self_ref_entry = make_entry(
            book,
            2,
            "【星轨罗盘】使用档案",
            &["星轨罗盘"],
            "【星轨罗盘】用于校准极夜航向，校验码 COMPASS-SELFREF-2。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo
            .put_book(book, 1, vec![altar_entry, self_ref_entry])
            .await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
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
            .unwrap();

        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "我走近祭坛查看刻痕。".to_string(),
            token_budget: 2000,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            ..Default::default()
        };

        // Direct unit assertion on `evaluate_local_sufficiency_gate`: source comment containing
        // `（参见【白塔守夜人】）` must NOT falsely self-cover the unrecalled target `白塔守夜人`.
        let book_names = ordered_unique_book_names(&req.scoped_books);
        let book_scope_by_name = build_book_scope_by_name(&req.scoped_books);
        let query_signals = build_query_signals(&req);
        let mut trace = WorldCompilerTurnTrace::default();
        let state = retrieve_and_score_candidates(
            &service,
            &req,
            &book_names,
            &book_scope_by_name,
            &query_signals,
            2000,
            &mut trace,
        )
        .await
        .unwrap()
        .expect("expected retrieved state for altar entry");
        assert_eq!(state.candidate_slate.len(), 1);
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &req,
                &state,
                &book_scope_by_name,
                &query_signals,
                2000,
                &trace,
            ),
            super::LocalSufficiencyDecision::InvokeAgent
        );

        // End-to-end verification: Agent LLM IS invoked (not skipped as `local_evidence_sufficient`).
        let u1 = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 1)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();
        let u1_c = u1.clone();
        let mock_llm = ScriptedAgentLlmClient::new(move |step, _| {
            assert_eq!(step, 1);
            ok_resp(
                serde_json::json!({
                    "action": "finish",
                    "rejected_false_positives": [],
                    "selected_world_facts": [u1_c],
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": [u1_c],
                    "lookup_queries": [],
                    "synthesized_craft_and_rules": null
                }),
                150,
                40,
            )
        });
        let result = service
            .plan_world_context(&req, Some(&mock_llm))
            .await
            .expect("unresolved target in source comment must invoke agent");
        assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 1);
        assert!(!result.trace.agent_skipped_sufficient);
        assert_ne!(
            result.trace.agent_skip_reason.as_deref(),
            Some("local_evidence_sufficient")
        );

        // Positive control: genuine self-heading `【星轨罗盘】使用档案` referencing `【星轨罗盘】`
        // still fast-paths as `Sufficient("local_evidence_sufficient")`.
        let self_req = PlannedWorldContextRequest {
            user_input: "请查看星轨罗盘的校准状态。".to_string(),
            ..req
        };
        let self_signals = build_query_signals(&self_req);
        let mut self_trace = WorldCompilerTurnTrace::default();
        let self_state = retrieve_and_score_candidates(
            &service,
            &self_req,
            &book_names,
            &book_scope_by_name,
            &self_signals,
            2000,
            &mut self_trace,
        )
        .await
        .unwrap()
        .expect("expected retrieved state for self-ref compass entry");
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &self_req,
                &self_state,
                &book_scope_by_name,
                &self_signals,
                2000,
                &self_trace,
            ),
            super::LocalSufficiencyDecision::Sufficient("local_evidence_sufficient")
        );

        // Codex vNext.9 Round 2 P2-02: Same-entry multi-unit sibling (same book + same uid,
        // distinct `unit_id`) whose title mentions `祭坛使用说明（参见【白塔守夜人】）` must ALSO
        // use `is_self_heading_match` and MUST NOT falsely mark the unrecalled `白塔守夜人`
        // target as covered.
        let mut multi_unit_state = state;
        let mut sibling_cand = multi_unit_state.candidate_slate[0].clone();
        sibling_cand.unit.unit_id = format!("{book}#1#u01:details");
        sibling_cand.unit.title = "祭坛使用说明（参见【白塔守夜人】）".to_string();
        sibling_cand.unit.compact_text = "补充铭文：触发后立即召唤【白塔守夜人】审查。".to_string();
        multi_unit_state
            .candidates_by_id
            .insert(sibling_cand.unit.unit_id.clone(), sibling_cand.clone());
        multi_unit_state.candidate_slate.push(sibling_cand);
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                    user_input: "我走近祭坛查看刻痕。".to_string(),
                    token_budget: 2000,
                    use_llm_reconstructor: true,
                    adaptive_retrieval_agent_enabled: true,
                    agent_max_steps: 3,
                    ..Default::default()
                },
                &multi_unit_state,
                &book_scope_by_name,
                &query_signals,
                2000,
                &trace,
            ),
            super::LocalSufficiencyDecision::InvokeAgent,
            "same-entry sibling unit title mentioning unrecalled target must not falsely cover it"
        );
    }

    /// Codex vNext.9 Round 2 P1-01 + P2-01 regression test:
    /// 1. Finish responses carrying `lookup_queries` share the EXACT same end-to-end `agent_deadline`
    ///    so a slow 1-hop router lookup aborts at the 2s deadline instead of hanging 4s+, sets
    ///    `agent_budget_capped = true` / `agent_skip_reason = Some("agent_timeout")`, accounts
    ///    for lookup time in `llm_stage_ms`, and preserves validated Finish selections.
    /// 2. Multi-step pre-send token admission enforces the previous step's provider-reported
    ///    `prompt_tokens` as the immutable prefix floor: with a 3,000-token budget and Step 1
    ///    reporting `1600 + 100` tokens (remaining = 1,300), Step 2 is blocked BEFORE sending even
    ///    when fast estimation of the full prompt is lower than 1,300.
    #[tokio::test]
    async fn finish_lookup_queries_obeys_deadline_and_step2_respects_reported_prefix_floor() {
        let book = "终审边界书";
        let e1 = make_entry(
            book,
            1,
            "白塔契约碑",
            &["契约碑"],
            "白塔契约碑矗立于北麓广场，刻有铭文 VERIFIED-FINISH-UNIT-01，触碰后可查阅【白塔守夜人】档案。",
            false,
            false,
        );
        let e2 = make_entry(
            book,
            2,
            "白塔守夜人",
            &["白塔守夜人"],
            "白塔守夜人负责夜间巡视，代号 WATCHER-LATE-02。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo.put_book(book, 1, vec![e1, e2]).await;
        let base_compiler_repo = Arc::new(StubWorldCompilerRepo::default());
        let base_service = WorldCompilerService::new(info_repo.clone(), base_compiler_repo.clone());
        base_service
            .compile_books(
                &[book.to_string()],
                &CompileBooksOptions {
                    force_recompile: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let u1 = base_compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 1)])
            .await
            .unwrap()[0]
            .unit_id
            .clone();

        // Part 1 (P1-01): Slow `search_units_fts` during Finish `lookup_queries` must abort at
        // the shared 2,000ms deadline while keeping the validated Finish unit `u1`.
        let search_delay_armed = Arc::new(AtomicBool::new(false));
        let slow_compiler_repo = Arc::new(SlowToolWorldCompilerRepo {
            inner: base_compiler_repo.clone(),
            search_delay: Duration::from_millis(4_000),
            search_delay_armed: Arc::clone(&search_delay_armed),
            read_siblings_delay: Duration::ZERO,
            read_siblings_delay_armed: Arc::new(AtomicBool::new(false)),
            fail_entry_lookup: Arc::new(AtomicBool::new(false)),
        });
        let slow_service = WorldCompilerService::new(info_repo.clone(), slow_compiler_repo);
        let u1_finish = u1.clone();
        let arm_on_finish = Arc::clone(&search_delay_armed);
        let finish_lookup_llm = ScriptedAgentLlmClient::new(move |step, _| {
            assert_eq!(step, 1);
            // Arm the 4,000ms search delay ONLY after Step 1's initial retrieval has finished,
            // so it strictly exercises Finish `lookup_queries` under the shared `agent_deadline`.
            arm_on_finish.store(true, Ordering::SeqCst);
            ok_resp(
                serde_json::json!({
                    "action": "finish",
                    "rejected_false_positives": [],
                    "selected_world_facts": [u1_finish],
                    "selected_characters": [],
                    "selected_skills": [],
                    "selected_references": [],
                    "need_verbatim_spans": [u1_finish],
                    "lookup_queries": ["白塔守夜人"],
                    "synthesized_craft_and_rules": null
                }),
                180,
                50,
            )
        });
        let start = std::time::Instant::now();
        let res_timeout = slow_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                    user_input: "我伸手抚摸契约碑的铭文。".to_string(),
                    token_budget: 2_000,
                    use_llm_reconstructor: true,
                    adaptive_retrieval_agent_enabled: true,
                    agent_max_steps: 3,
                    agent_timeout_ms: 2_000,
                    ..Default::default()
                },
                Some(&finish_lookup_llm),
            )
            .await
            .expect("finish lookup_queries timeout must degrade cleanly");
        let elapsed_ms = start.elapsed().as_millis();
        assert!(
            elapsed_ms < 3_200,
            "finish lookup_queries must abort near 2,000ms deadline, took {elapsed_ms}ms"
        );
        assert!(res_timeout.trace.agent_budget_capped);
        assert_eq!(
            res_timeout.trace.agent_skip_reason.as_deref(),
            Some("agent_timeout")
        );
        assert!(
            res_timeout
                .trace
                .diagnostics
                .iter()
                .any(|d| d.contains("router_1hop_lookup_timeout")),
            "expected router_1hop_lookup_timeout diagnostic: {:?}",
            res_timeout.trace.diagnostics
        );
        assert!(
            res_timeout.trace.llm_stage_ms >= 1_800,
            "llm_stage_ms must include timed-out finish lookup_queries latency, got {}ms",
            res_timeout.trace.llm_stage_ms
        );
        assert!(
            res_timeout.brief.text.contains("VERIFIED-FINISH-UNIT-01"),
            "validated finish selection must be preserved on lookup_queries timeout"
        );

        // Part 2 (P2-01): Monotonic observed-prefix floor blocks Step 2 when Step 1 reported
        // `1600 + 100 = 1700` on a `3000` budget (remaining = 1300 < 1600 + delta + 256), even
        // though fast estimation of the full Step 2 prompt is well below 1300.
        let u1_read = u1.clone();
        let prefix_floor_llm = ScriptedAgentLlmClient::new(move |step, _| {
            assert_eq!(
                step, 1,
                "Step 2 must be blocked before sending by observed 1600-token prefix floor"
            );
            ok_resp(
                serde_json::json!({
                    "action": "tool_call",
                    "read_unit_context": [u1_read],
                    "search_units": []
                }),
                1_600,
                100,
            )
        });
        let res_prefix = base_service
            .plan_world_context(
                &PlannedWorldContextRequest {
                    scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                    user_input: "我伸手抚摸契约碑的铭文。".to_string(),
                    token_budget: 2_000,
                    use_llm_reconstructor: true,
                    adaptive_retrieval_agent_enabled: true,
                    agent_max_steps: 3,
                    agent_max_total_tokens: 3_000,
                    ..Default::default()
                },
                Some(&prefix_floor_llm),
            )
            .await
            .expect("prefix floor cap must fall back locally without error");
        assert_eq!(prefix_floor_llm.call_count.load(Ordering::SeqCst), 1);
        assert!(res_prefix.trace.agent_budget_capped);
        assert_eq!(
            res_prefix.trace.agent_skip_reason.as_deref(),
            Some("agent_token_budget_exhausted")
        );
        assert!(res_prefix.brief.text.contains("VERIFIED-FINISH-UNIT-01"));
    }

    #[tokio::test]
    async fn format_agnostic_cross_reference_wakes_agent_without_brackets() {
        // Verify broadened delimiter extraction and status-bar / noise rejection directly.
        let extracted = super::extract_bracketed_cross_references(
            "唤醒【月蚀仪式】、唤醒《星辰秘典》、唤醒「赤月血脉」、唤醒『守夜人誓约』、唤醒[血脉觉醒检定]、参见[规则]:凛冬圣印反制，忽略【雾港观测记录｜气压稳定｜灯塔正常】与[HP=100|MP=50]与[a]。",
        );
        for expected in [
            "月蚀仪式",
            "星辰秘典",
            "赤月血脉",
            "守夜人誓约",
            "血脉觉醒检定",
            "凛冬圣印反制",
        ] {
            assert!(
                extracted.iter().any(|item| item == expected),
                "expected `{expected}` in extracted cross-refs: {extracted:?}"
            );
        }
        assert!(
            !extracted
                .iter()
                .any(|item| item.contains('｜') || item.contains('|') || item.contains('=')),
            "status-bar templates must be rejected: {extracted:?}"
        );

        let book = "无括号多跳闭环书";
        let hop1_variants = [
            "唤醒【月蚀仪式】",
            "唤醒月蚀仪式",
            "唤醒《月蚀仪式》",
            "唤醒「月蚀仪式」",
            "唤醒[月蚀仪式]",
        ];

        for (variant_idx, hop1_ref_phrase) in hop1_variants.iter().enumerate() {
            let mut hop1 = make_entry(
                book,
                1,
                "滴血银匕",
                &["银匕首"],
                &format!(
                    "滴血银匕是仪祭短刃，每当血槽沾染鲜血时短刃会发出低沉嗡鸣并立刻{hop1_ref_phrase}（HOP1_SILVER_DAGGER）。"
                ),
                false,
                false,
            );
            hop1.prevent_recursion = true;

            let mut hop2 = make_entry(
                book,
                2,
                "月蚀仪式",
                &["月蚀仪式"],
                "月蚀仪式是银月教团失传的禁忌共鸣术式，唤醒后会令持有者体内的赤月血脉苏醒（HOP2_ECLIPSE_RITUAL）。",
                false,
                false,
            );
            hop2.prevent_recursion = true;
            hop2.exclude_recursion = true;

            let mut hop3 = make_entry(
                book,
                3,
                "赤月血脉",
                &["赤月血脉"],
                "赤月血脉苏醒后双瞳转为猩红，紧接着会引动血脉觉醒检定（HOP3_CRIMSON_BLOODLINE）。",
                false,
                false,
            );
            hop3.prevent_recursion = true;
            hop3.exclude_recursion = true;

            let mut hop4 = make_entry(
                book,
                4,
                "血脉觉醒检定",
                &["血脉觉醒检定"],
                "血脉觉醒检定公式：2d6 + 意志 >= 9（HOP4_AWAKENING_CHECK），失败陷入红月狂化。",
                false,
                false,
            );
            hop4.prevent_recursion = true;
            hop4.exclude_recursion = true;

            let tavern = make_entry(
                book,
                5,
                "旧港口酒馆",
                &["旧港口酒馆", "热麦酒"],
                "【旧港口酒馆】坐落在雾港石阶尽头的老牌木屋酒馆，老板娘玛尔塔的招牌是加了肉桂与丁香的热麦酒，每杯售价 3 枚铜币（SIMPLE_TAVERN_FACT）。",
                false,
                false,
            );

            let info_repo = Arc::new(StubWorldInfoRepo::default());
            info_repo
                .put_book(book, 1, vec![hop1, hop2, hop3, hop4, tavern])
                .await;
            let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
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
                .unwrap();

            let req = PlannedWorldContextRequest {
                scoped_books: vec![(WorldBookScope::Character, book.to_string())],
                user_input: "我划破指尖，把一滴血滴在银匕首的凹槽上。".to_string(),
                token_budget: 4000,
                use_llm_reconstructor: true,
                adaptive_retrieval_agent_enabled: true,
                agent_max_steps: 4,
                ..Default::default()
            };
            let book_names = ordered_unique_book_names(&req.scoped_books);
            let book_scope_by_name = build_book_scope_by_name(&req.scoped_books);
            let query_signals = build_query_signals(&req);
            let mut trace = WorldCompilerTurnTrace::default();
            let state = retrieve_and_score_candidates(
                &service,
                &req,
                &book_names,
                &book_scope_by_name,
                &query_signals,
                4000,
                &mut trace,
            )
            .await
            .unwrap()
            .expect("expected retrieved state for hop1");
            assert_eq!(
                super::evaluate_local_sufficiency_gate(
                    &req,
                    &state,
                    &book_scope_by_name,
                    &query_signals,
                    4000,
                    &trace,
                ),
                super::LocalSufficiencyDecision::InvokeAgent,
                "variant #{variant_idx} (`{hop1_ref_phrase}`) must wake Agent instead of returning Sufficient"
            );

            // End-to-end 4-hop recovery with completely bracketless `唤醒月蚀仪式`.
            if *hop1_ref_phrase == "唤醒月蚀仪式" {
                let u1 = compiler_repo
                    .list_compiled_units_for_entries(&[(book.to_string(), 1)])
                    .await
                    .unwrap()[0]
                    .unit_id
                    .clone();
                let u2 = compiler_repo
                    .list_compiled_units_for_entries(&[(book.to_string(), 2)])
                    .await
                    .unwrap()[0]
                    .unit_id
                    .clone();
                let u3 = compiler_repo
                    .list_compiled_units_for_entries(&[(book.to_string(), 3)])
                    .await
                    .unwrap()[0]
                    .unit_id
                    .clone();
                let u4 = compiler_repo
                    .list_compiled_units_for_entries(&[(book.to_string(), 4)])
                    .await
                    .unwrap()[0]
                    .unit_id
                    .clone();
                let (u1_c, u2_c, u3_c, u4_c) = (u1.clone(), u2.clone(), u3.clone(), u4.clone());
                let mock_llm = ScriptedAgentLlmClient::new(move |step, _| match step {
                    1 => ok_resp(
                        serde_json::json!({
                            "action": "tool_call",
                            "read_unit_context": [u1_c],
                            "search_units": ["月蚀仪式"]
                        }),
                        140,
                        30,
                    ),
                    2 => ok_resp(
                        serde_json::json!({
                            "action": "tool_call",
                            "read_unit_context": [u2_c],
                            "search_units": ["赤月血脉"]
                        }),
                        220,
                        32,
                    ),
                    3 => ok_resp(
                        serde_json::json!({
                            "action": "tool_call",
                            "read_unit_context": [u3_c],
                            "search_units": ["血脉觉醒检定"]
                        }),
                        290,
                        34,
                    ),
                    4 => ok_resp(
                        serde_json::json!({
                            "action": "finish",
                            "rejected_false_positives": [],
                            "selected_world_facts": [u1_c, u2_c, u3_c],
                            "selected_characters": [],
                            "selected_skills": [u4_c],
                            "selected_references": [],
                            "need_verbatim_spans": [u1_c, u2_c, u3_c, u4_c],
                            "lookup_queries": [],
                            "synthesized_craft_and_rules": null
                        }),
                        360,
                        70,
                    ),
                    other => panic!("unexpected step {other}"),
                });
                let result = service
                    .plan_world_context(&req, Some(&mock_llm))
                    .await
                    .expect("bracketless 4-hop chain must recover all 4 hops");
                assert_eq!(mock_llm.call_count.load(Ordering::SeqCst), 4);
                assert!(!result.trace.agent_skipped_sufficient);
                for marker in [
                    "HOP1_SILVER_DAGGER",
                    "HOP2_ECLIPSE_RITUAL",
                    "HOP3_CRIMSON_BLOODLINE",
                    "2d6 + 意志 >= 9",
                ] {
                    assert!(
                        result.brief.text.contains(marker),
                        "bracketless 4-hop brief missing `{marker}`:\n{}",
                        result.brief.text
                    );
                }

                // Positive control 1: `旧港口酒馆` in the same book MUST still return Sufficient (0 LLM calls).
                let tavern_req = PlannedWorldContextRequest {
                    user_input: "我推开旧港口酒馆的木门，坐到吧台前点了一杯热麦酒。".to_string(),
                    ..req.clone()
                };
                let never_llm = ScriptedAgentLlmClient::new(|step, _| {
                    panic!("positive control 旧港口酒馆 must skip LLM (got step {step})")
                });
                let tavern_res = service
                    .plan_world_context(&tavern_req, Some(&never_llm))
                    .await
                    .expect("旧港口酒馆 positive control succeeds with 0 LLM calls");
                assert_eq!(never_llm.call_count.load(Ordering::SeqCst), 0);
                assert!(tavern_res.trace.agent_skipped_sufficient);
                assert_eq!(
                    tavern_res.trace.agent_skip_reason.as_deref(),
                    Some("local_evidence_sufficient")
                );
                assert!(tavern_res.brief.text.contains("SIMPLE_TAVERN_FACT"));
            }
        }

        // Positive control 2: `雾港观测记录 + 白雾警铃` (inline 「琥珀信号灯」/「第三内港泊位」 quotes
        // without matching unloaded entries) MUST still return Sufficient with 0 LLM calls.
        let s4_book = "雾港观测正控书";
        let contract = make_entry(
            s4_book,
            1,
            "雾港观测记录",
            &[],
            "每次回复结尾必须另起一行严格附带固定标签：【雾港观测记录｜气压稳定｜灯塔正常】。本条为每回合强制输出契约，任何情况下都不可省略或改写。",
            true,
            false,
        );
        let playbook = make_entry(
            s4_book,
            2,
            "防波堤白雾警铃应急手册",
            &["白雾警铃", "防波堤"],
            "【防波堤白雾警铃应急手册】（FOGPORT_ALARM_PLAYBOOK）\n一旦防波堤拉响三声短促的「白雾警铃」，港务值守员必须立刻按顺序执行以下三条铁律：\n1. 第一时间点燃塔顶「琥珀信号灯」警示外海船只；\n2. 引导全部小型渔船撤入「第三内港泊位」避险；\n3. 严禁在警铃解除前独自下海打捞，违者记「港务违纪扣分 5 点」。",
            false,
            false,
        );
        let decoy = make_entry(
            s4_book,
            3,
            "北坞修船排期",
            &["干船坞"],
            "北岸干船坞每月逢初五清淤检修，仅接待龙骨受损超过三尺的远洋帆船。",
            false,
            false,
        );
        let s4_info_repo = Arc::new(StubWorldInfoRepo::default());
        s4_info_repo
            .put_book(s4_book, 1, vec![contract, playbook, decoy])
            .await;
        let s4_compiler_repo = Arc::new(StubWorldCompilerRepo::default());
        let s4_service = WorldCompilerService::new(s4_info_repo, s4_compiler_repo);
        s4_service
            .compile_books(
                &[s4_book.to_string()],
                &CompileBooksOptions {
                    force_recompile: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let s4_req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, s4_book.to_string())],
            user_input: "防波堤那边突然响起了三声短促的白雾警铃，作为值守员我现在应该怎么处置？"
                .to_string(),
            token_budget: 2500,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            ..Default::default()
        };
        let s4_never_llm = ScriptedAgentLlmClient::new(|step, _| {
            panic!("positive control 雾港观测记录 + 白雾警铃 must skip LLM (got step {step})")
        });
        let s4_res = s4_service
            .plan_world_context(&s4_req, Some(&s4_never_llm))
            .await
            .expect("雾港观测记录 + 白雾警铃 positive control succeeds with 0 LLM calls");
        assert_eq!(s4_never_llm.call_count.load(Ordering::SeqCst), 0);
        assert!(s4_res.trace.agent_skipped_sufficient);
        assert_eq!(
            s4_res.trace.agent_skip_reason.as_deref(),
            Some("local_evidence_sufficient")
        );
        assert!(s4_res.brief.text.contains("FOGPORT_ALARM_PLAYBOOK"));
    }

    #[tokio::test]
    async fn compiled_triple_outgoing_edge_wakes_agent_for_unloaded_target() {
        let book = "三元组出边闭环书";
        // Entry 1 body uses a pure paraphrase ("古塔深处的冰封力场") with ZERO lexical/bracket match
        // to Entry 2 ("永冬结界"); only the compiled IR outgoing triple links `(寒霜护符 -> 永冬结界)`.
        let e1 = make_entry(
            book,
            1,
            "寒霜护符",
            &["寒霜护符"],
            "寒霜护符是北境遗留的古银挂坠，佩戴时可与古塔深处的冰封力场产生共鸣（TRIPLE_AMULET_01）。",
            false,
            false,
        );
        let e2 = make_entry(
            book,
            2,
            "永冬结界",
            &["永冬结界"],
            "永冬结界是霜塔核心禁制，触发后会在三回合内封锁一切火焰术式（TRIPLE_BARRIER_02）。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo.put_book(book, 1, vec![e1.clone(), e2]).await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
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
            .unwrap();

        let existing_u1 = compiler_repo
            .list_compiled_units_for_entries(&[(book.to_string(), 1)])
            .await
            .unwrap();
        let existing_e1 = compiler_repo
            .list_compiled_entries_for_keys(&[(book.to_string(), 1)])
            .await
            .unwrap()
            .pop()
            .unwrap();
        let u1_id = existing_u1[0].unit_id.clone();

        compiler_repo
            .upsert_compiled_entry_bundle(CompiledEntryBundle {
                entry: existing_e1,
                units: existing_u1,
                triples: vec![CompiledTriple {
                    book_name: book.to_string(),
                    uid: 1,
                    subject: "寒霜护符".to_string(),
                    predicate: "resonates_with".to_string(),
                    object: "永冬结界".to_string(),
                    view_kind: TripleViewKind::World,
                    unit_id: u1_id.clone(),
                    weight: 0.9,
                }],
            })
            .await
            .unwrap();

        let req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            user_input: "我把寒霜护符贴近胸口感受它的温度。".to_string(),
            token_budget: 2500,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            ..Default::default()
        };
        let book_names = ordered_unique_book_names(&req.scoped_books);
        let book_scope_by_name = build_book_scope_by_name(&req.scoped_books);
        let query_signals = build_query_signals(&req);
        let mut trace = WorldCompilerTurnTrace::default();
        let mut state = retrieve_and_score_candidates(
            &service,
            &req,
            &book_names,
            &book_scope_by_name,
            &query_signals,
            2500,
            &mut trace,
        )
        .await
        .unwrap()
        .expect("expected retrieved state for amulet entry");

        // Verify `retrieve_and_score_candidates` populated outgoing triple target from `local_ppr_triples`.
        let recorded_targets = state
            .outgoing_triple_targets_by_entry
            .get(&(book.to_string(), 1))
            .expect("expected outgoing triple targets for entry 1");
        assert!(
            recorded_targets.iter().any(|t| t == "永冬结界"),
            "expected `永冬结界` in outgoing_triple_targets_by_entry: {recorded_targets:?}"
        );

        // Keep ONLY entry 1 in `candidate_slate` so entry 2 (`永冬结界`) is strictly unloaded
        // (mirroring coarse/capped retrieval where the target has not yet been loaded).
        state.candidate_slate.retain(|c| c.unit.uid == 1);
        assert_eq!(state.candidate_slate.len(), 1);
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &req,
                &state,
                &book_scope_by_name,
                &query_signals,
                2500,
                &trace,
            ),
            super::LocalSufficiencyDecision::InvokeAgent,
            "outgoing CompiledTriple pointing to eligible unloaded target must wake Agent"
        );

        // Negative control A: if the target entry is ineligible, outgoing triple must NOT wake Agent.
        let mut ineligible_state = state;
        ineligible_state
            .ineligible_entries
            .insert((book.to_string(), 2));
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &req,
                &ineligible_state,
                &book_scope_by_name,
                &query_signals,
                2500,
                &trace,
            ),
            super::LocalSufficiencyDecision::Sufficient("local_evidence_sufficient"),
            "outgoing triple pointing only to an ineligible entry must not falsely wake Agent"
        );

        // Negative control B: with entry 2 eligible again but outgoing triple removed, pure paraphrase
        // body returns Sufficient (proving the outgoing triple edge is what triggered InvokeAgent).
        ineligible_state
            .ineligible_entries
            .remove(&(book.to_string(), 2));
        ineligible_state.outgoing_triple_targets_by_entry.clear();
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &req,
                &ineligible_state,
                &book_scope_by_name,
                &query_signals,
                2500,
                &trace,
            ),
            super::LocalSufficiencyDecision::Sufficient("local_evidence_sufficient")
        );
    }

    #[tokio::test]
    async fn short_atmospheric_reactions_do_not_trigger_zero_hit_rescue() {
        let book = "零命中意图门控书";
        let target = make_entry(
            book,
            1,
            "黑蚀泉眼与祈愿反噬",
            &["黑蚀泉眼", "祈愿反噬"],
            "【黑蚀泉眼｜祈愿反噬规则】凡向黑蚀泉眼投落乌锈古钱祈求私欲者，须进行心智抗蚀检定 2d6 + 冷静 >= 10（ZERO_HIT_INTENT_GATE_RULE）。",
            false,
            false,
        );
        let decoy = make_entry(
            book,
            2,
            "雾港钟表行价目",
            &["钟表行"],
            "雾港钟表行承接发条怀表洗油、游丝校正与铜壳抛光业务，常规保养收费四枚银币。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo.put_book(book, 1, vec![target, decoy]).await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
        let service = WorldCompilerService::new(info_repo, compiler_repo);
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
            .unwrap();

        let base_req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            token_budget: 2500,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            ..Default::default()
        };
        let book_names = ordered_unique_book_names(&base_req.scoped_books);
        let book_scope_by_name = build_book_scope_by_name(&base_req.scoped_books);

        // 1. All 6 short phatic/atmospheric reactions MUST return `SkipNoCandidates` and make 0 LLM calls.
        for short_input in [
            "嗯",
            "继续",
            "我点头",
            "我点点头",
            "我笑了笑。",
            "我看着窗外的云。",
        ] {
            let req = PlannedWorldContextRequest {
                user_input: short_input.to_string(),
                ..base_req.clone()
            };
            let signals = build_query_signals(&req);
            let mut trace = WorldCompilerTurnTrace::default();
            let state = retrieve_and_score_candidates(
                &service,
                &req,
                &book_names,
                &book_scope_by_name,
                &signals,
                2500,
                &mut trace,
            )
            .await
            .unwrap()
            .expect("expected retrieved zero-hit state");
            assert_eq!(
                super::evaluate_local_sufficiency_gate(
                    &req,
                    &state,
                    &book_scope_by_name,
                    &signals,
                    2500,
                    &trace,
                ),
                super::LocalSufficiencyDecision::SkipNoCandidates,
                "short/atmospheric turn `{short_input}` must not trigger ZeroHitRescue"
            );

            let never_llm = ScriptedAgentLlmClient::new(move |step, _| {
                panic!("short input `{short_input}` must make 0 Agent LLM calls (got step {step})")
            });
            let res = service
                .plan_world_context(&req, Some(&never_llm))
                .await
                .expect("short zero-hit turn completes cleanly without LLM");
            assert_eq!(never_llm.call_count.load(Ordering::SeqCst), 0);
            assert!(!res.trace.agent_zero_hit_rescue);
            assert_eq!(res.trace.agent_steps_used, 0);
        }

        // 2. Real lore/mechanics inquiry turns MUST still trigger `ZeroHitRescue`.
        for rescue_input in [
            "我想在雨夜把那枚发黑的铜币放进喷泉池底许愿，会触发什么后果？",
            "许愿泉的代价是什么？",
        ] {
            let req = PlannedWorldContextRequest {
                user_input: rescue_input.to_string(),
                ..base_req.clone()
            };
            let signals = build_query_signals(&req);
            let mut trace = WorldCompilerTurnTrace::default();
            let state = retrieve_and_score_candidates(
                &service,
                &req,
                &book_names,
                &book_scope_by_name,
                &signals,
                2500,
                &mut trace,
            )
            .await
            .unwrap()
            .expect("expected retrieved zero-hit state");
            assert_eq!(
                super::evaluate_local_sufficiency_gate(
                    &req,
                    &state,
                    &book_scope_by_name,
                    &signals,
                    2500,
                    &trace,
                ),
                super::LocalSufficiencyDecision::ZeroHitRescue,
                "substantive/inquiry turn `{rescue_input}` must trigger ZeroHitRescue"
            );
        }

        // 3. Short 7-char input with weak raw vector signal (>= 0.20) or weak header bigram overlap
        //    DOES trigger `ZeroHitRescue`.
        let vec_req = PlannedWorldContextRequest {
            user_input: "我看着窗外的云。".to_string(),
            ..base_req.clone()
        };
        let vec_signals = build_query_signals(&vec_req);
        let mut vec_trace = WorldCompilerTurnTrace::default();
        let mut vec_state = retrieve_and_score_candidates(
            &service,
            &vec_req,
            &book_names,
            &book_scope_by_name,
            &vec_signals,
            2500,
            &mut vec_trace,
        )
        .await
        .unwrap()
        .expect("expected retrieved zero-hit state");
        vec_state.max_raw_vector_score = 0.22;
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &vec_req,
                &vec_state,
                &book_scope_by_name,
                &vec_signals,
                2500,
                &vec_trace,
            ),
            super::LocalSufficiencyDecision::ZeroHitRescue,
            "raw vector cosine >= 0.20 should unlock ZeroHitRescue when content_chars >= 6"
        );
    }

    #[tokio::test]
    async fn loaded_heading_prefix_or_substring_does_not_mask_distinct_unloaded_dependency() {
        let book = "标题前缀边界书";
        let record_entry = make_entry(
            book,
            1,
            "月蚀仪式记录",
            &["月蚀仪式记录"],
            "若要启动秘术，必须先唤醒月蚀仪式。",
            false,
            false,
        );
        let ritual_entry = make_entry(
            book,
            2,
            "月蚀仪式",
            &["月蚀仪式"],
            "月蚀仪式将唤醒赤月血脉，仪式失败者须承受血蚀反噬。",
            false,
            false,
        );
        let compass_guide = make_entry(
            book,
            3,
            "星轨罗盘：基础指南",
            &["星轨罗盘"],
            "【星轨罗盘】用于校准极夜航向，启动前须校零。",
            false,
            false,
        );
        let compass_cal = make_entry(
            book,
            4,
            "星轨罗盘（校准版）",
            &["校准版罗盘"],
            "【星轨罗盘】校准版附带磁偏角补偿刻度。",
            false,
            false,
        );
        let dagger_entry = make_entry(
            book,
            5,
            "银匕首",
            &["银匕首"],
            "银匕首刻满晦暗符文，滴血后将触发月蚀仪式。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo
            .put_book(
                book,
                1,
                vec![
                    record_entry,
                    ritual_entry,
                    compass_guide,
                    compass_cal,
                    dagger_entry,
                ],
            )
            .await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
        let service = WorldCompilerService::new(info_repo, compiler_repo);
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
            .unwrap();

        let base_req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            token_budget: 2500,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            ..Default::default()
        };
        let book_names = ordered_unique_book_names(&base_req.scoped_books);
        let book_scope_by_name = build_book_scope_by_name(&base_req.scoped_books);

        // 1. Codex P2-2 counter-example: loaded `月蚀仪式记录` referencing unloaded `月蚀仪式`
        //    must NOT self-cover `月蚀仪式` -> must return `InvokeAgent`.
        let req_record = PlannedWorldContextRequest {
            user_input: "我翻开这本泛黄的月蚀仪式记录。".to_string(),
            ..base_req.clone()
        };
        let sig_record = build_query_signals(&req_record);
        let mut trace_record = WorldCompilerTurnTrace::default();
        let mut state_record = retrieve_and_score_candidates(
            &service,
            &req_record,
            &book_names,
            &book_scope_by_name,
            &sig_record,
            2500,
            &mut trace_record,
        )
        .await
        .unwrap()
        .expect("expected retrieved state for 月蚀仪式记录");
        state_record.candidate_slate.retain(|c| c.unit.uid == 1);
        assert_eq!(state_record.candidate_slate.len(), 1);
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &req_record,
                &state_record,
                &book_scope_by_name,
                &sig_record,
                2500,
                &trace_record,
            ),
            super::LocalSufficiencyDecision::InvokeAgent,
            "loaded `月蚀仪式记录` must not mask distinct unloaded dependency `月蚀仪式`"
        );

        // 2. Non-same-entry superstring trap: loaded `银匕首` + loaded `月蚀仪式记录` must NOT
        //    mask distinct unloaded dependency `月蚀仪式` via substring `contains`.
        let req_both = PlannedWorldContextRequest {
            user_input: "我同时拿起银匕首和月蚀仪式记录。".to_string(),
            ..base_req.clone()
        };
        let sig_both = build_query_signals(&req_both);
        let mut trace_both = WorldCompilerTurnTrace::default();
        let mut state_both = retrieve_and_score_candidates(
            &service,
            &req_both,
            &book_names,
            &book_scope_by_name,
            &sig_both,
            2500,
            &mut trace_both,
        )
        .await
        .unwrap()
        .expect("expected retrieved state for 银匕首 + 月蚀仪式记录");
        state_both
            .candidate_slate
            .retain(|c| c.unit.uid == 1 || c.unit.uid == 5);
        assert_eq!(state_both.candidate_slate.len(), 2);
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &req_both,
                &state_both,
                &book_scope_by_name,
                &sig_both,
                2500,
                &trace_both,
            ),
            super::LocalSufficiencyDecision::InvokeAgent,
            "another loaded entry `月蚀仪式记录` must not cover unloaded `月蚀仪式` via substring contains"
        );

        // 3. Positive controls: genuine delimiter-bounded self-headings `星轨罗盘：基础指南`
        //    and `星轨罗盘（校准版）` still return `Sufficient`.
        assert!(!super::is_self_heading_match("月蚀仪式记录", "月蚀仪式"));
        assert!(super::is_self_heading_match(
            "星轨罗盘：基础指南",
            "星轨罗盘"
        ));
        assert!(super::is_self_heading_match(
            "星轨罗盘（校准版）",
            "星轨罗盘"
        ));

        let req_compass = PlannedWorldContextRequest {
            user_input: "我拿出星轨罗盘准备校准航向。".to_string(),
            ..base_req
        };
        let sig_compass = build_query_signals(&req_compass);
        let mut trace_compass = WorldCompilerTurnTrace::default();
        let mut state_compass = retrieve_and_score_candidates(
            &service,
            &req_compass,
            &book_names,
            &book_scope_by_name,
            &sig_compass,
            2500,
            &mut trace_compass,
        )
        .await
        .unwrap()
        .expect("expected retrieved state for 星轨罗盘：基础指南");
        state_compass.candidate_slate.retain(|c| c.unit.uid == 3);
        assert_eq!(state_compass.candidate_slate.len(), 1);
        assert_eq!(
            super::evaluate_local_sufficiency_gate(
                &req_compass,
                &state_compass,
                &book_scope_by_name,
                &sig_compass,
                2500,
                &trace_compass,
            ),
            super::LocalSufficiencyDecision::Sufficient("local_evidence_sufficient"),
            "genuine delimiter-bounded self-heading `星轨罗盘：基础指南` must stay Sufficient"
        );
    }

    #[tokio::test]
    async fn zero_hit_length_thresholds_use_post_dismissal_active_text() {
        let book = "否定过滤长度门控书";
        let target = make_entry(
            book,
            1,
            "黑蚀泉眼与祈愿反噬",
            &["黑蚀泉眼", "祈愿反噬"],
            "【黑蚀泉眼｜祈愿反噬规则】凡向黑蚀泉眼投落乌锈古钱祈求私欲者，须进行心智抗蚀检定 2d6 + 冷静 >= 10。",
            false,
            false,
        );

        let info_repo = Arc::new(StubWorldInfoRepo::default());
        info_repo.put_book(book, 1, vec![target]).await;
        let compiler_repo = Arc::new(StubWorldCompilerRepo::default());
        let service = WorldCompilerService::new(info_repo, compiler_repo);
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
            .unwrap();

        let base_req = PlannedWorldContextRequest {
            scoped_books: vec![(WorldBookScope::Character, book.to_string())],
            token_budget: 2500,
            use_llm_reconstructor: true,
            adaptive_retrieval_agent_enabled: true,
            agent_max_steps: 3,
            ..Default::default()
        };
        let book_names = ordered_unique_book_names(&base_req.scoped_books);
        let book_scope_by_name = build_book_scope_by_name(&base_req.scoped_books);

        // 1. Long dismissed prefix (>= 14 raw chars) + short reaction MUST return
        //    `SkipNoCandidates` and make 0 LLM calls (both < 6 active chars and 6..13 active chars).
        for dismissed_short_input in [
            "刚才那些废话先不管，别再提那些旧设定了，我点头",
            "刚才那些废话先不管，别再提那些旧设定了，我看着窗外的云。",
        ] {
            let req = PlannedWorldContextRequest {
                user_input: dismissed_short_input.to_string(),
                ..base_req.clone()
            };
            let signals = build_query_signals(&req);
            assert!(
                !signals.dismissed_clause_lower.is_empty(),
                "fixture `{dismissed_short_input}` must parse dismissed clauses"
            );
            let mut trace = WorldCompilerTurnTrace::default();
            let state = retrieve_and_score_candidates(
                &service,
                &req,
                &book_names,
                &book_scope_by_name,
                &signals,
                2500,
                &mut trace,
            )
            .await
            .unwrap()
            .expect("expected retrieved zero-hit state");
            assert_eq!(
                super::evaluate_local_sufficiency_gate(
                    &req,
                    &state,
                    &book_scope_by_name,
                    &signals,
                    2500,
                    &trace,
                ),
                super::LocalSufficiencyDecision::SkipNoCandidates,
                "dismissed prefix must not inflate length threshold for `{dismissed_short_input}`"
            );

            let never_llm = ScriptedAgentLlmClient::new(move |step, _| {
                panic!(
                    "post-dismissal short input `{dismissed_short_input}` must make 0 LLM calls (got step {step})"
                )
            });
            let res = service
                .plan_world_context(&req, Some(&never_llm))
                .await
                .expect("post-dismissal short turn completes cleanly without LLM");
            assert_eq!(never_llm.call_count.load(Ordering::SeqCst), 0);
            assert!(!res.trace.agent_zero_hit_rescue);
            assert_eq!(res.trace.agent_steps_used, 0);
        }

        // 2. Positive control: dismissed prefix followed by substantive (>= 14 active chars)
        //    or inquiry active clause STILL triggers `ZeroHitRescue`.
        for dismissed_substantive_input in [
            "刚才那些废话先不管，我想在雨夜把那枚发黑的铜币放进喷泉池底许愿。",
            "别再提那些旧设定了，许愿泉的代价是什么？",
        ] {
            let req = PlannedWorldContextRequest {
                user_input: dismissed_substantive_input.to_string(),
                ..base_req.clone()
            };
            let signals = build_query_signals(&req);
            let mut trace = WorldCompilerTurnTrace::default();
            let state = retrieve_and_score_candidates(
                &service,
                &req,
                &book_names,
                &book_scope_by_name,
                &signals,
                2500,
                &mut trace,
            )
            .await
            .unwrap()
            .expect("expected retrieved zero-hit state");
            assert_eq!(
                super::evaluate_local_sufficiency_gate(
                    &req,
                    &state,
                    &book_scope_by_name,
                    &signals,
                    2500,
                    &trace,
                ),
                super::LocalSufficiencyDecision::ZeroHitRescue,
                "substantive/inquiry post-dismissal text `{dismissed_substantive_input}` must still trigger ZeroHitRescue"
            );
        }
    }
}
