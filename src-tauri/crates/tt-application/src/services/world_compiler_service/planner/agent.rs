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
    is_generic_everyday_term, normalize_entity_token, split_compound_world_key,
    strip_acu_meta_comment,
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
    UncertainDependencyHint, ZERO_HIT_RESCUE_MIN_RAW_VECTOR_SCORE,
    apply_ambiguous_only_router_guard, evaluate_router_lookup_unit_candidate, header_looks_sensory,
    is_gameplay_mechanics_unit, is_js_regex_key, is_pinned_turn_contract, is_style_rule_unit,
    is_turn_contract_unit, search_hybrid_units_for_agent,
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
const ZERO_HIT_RESCUE_ACK_FILLERS: &[&str] = &[
    "嗯",
    "嗯嗯",
    "哦",
    "啊",
    "好",
    "好的",
    "行",
    "继续",
    "明白",
    "知道了",
    "ok",
    "okay",
    "yes",
    "continue",
];
const ZERO_HIT_RESCUE_INQUIRY_CUES: &[&str] = &[
    "吗",
    "呢",
    "能否",
    "能不能",
    "反击",
    "格挡",
    "闪避",
    "检定",
    "判定",
    "触发",
    "后果",
    "规则",
    "机制",
    "效果",
    "代价",
    "仪式",
    "禁忌",
    "传说",
    "秘密",
    "来历",
    "什么",
    "怎么",
    "如何",
    "为何",
    "为什么",
    "what",
    "how",
    "why",
    "can i",
    "rule",
    "effect",
    "trigger",
    "consequence",
    "check",
    "ritual",
    "counter",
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
    // 0. Any truncated local closure frontier or eligible uncertain compiled dependency edge
    //    requires Agent reasoning — even when `non_pinned` is empty (e.g. seeded from a
    //    turn-grounded pinned turn contract).
    let sensory_manifest_books = collect_sensory_manifest_books(state);
    if state.closure_truncated
        || state
            .uncertain_dependency_hints
            .iter()
            .any(|hint| is_uncertain_hint_eligible(hint, state, &sensory_manifest_books))
    {
        return LocalSufficiencyDecision::InvokeAgent;
    }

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

    // Case B — Routine Clear Turn / Completed Local Dependency Closure Zero-Call Fast Path.

    // 1. Compact Slate: allow <= 2 primary distinct entries PLUS deterministic high-confidence
    //    closure entries (<= 12 non-pinned units when closure ran, or <= 4 otherwise).
    let closure_ran = !state.closure_added_entries.is_empty();
    let max_non_pinned_units = if closure_ran { 12 } else { 4 };
    if non_pinned.len() > max_non_pinned_units {
        return LocalSufficiencyDecision::InvokeAgent;
    }
    let primary_distinct_entries: HashSet<(&str, i64)> = non_pinned
        .iter()
        .filter(|c| {
            !state
                .closure_added_entries
                .contains(&(c.unit.book_name.clone(), c.unit.uid))
        })
        .map(|c| (c.unit.book_name.as_str(), c.unit.uid))
        .collect();
    if primary_distinct_entries.len() > 2 {
        return LocalSufficiencyDecision::InvokeAgent;
    }

    // 2. Every candidate is strongly grounded in this turn (including deterministic
    //    DependencyClosure) and locally admissible (no ungrounded CONSTANT blue-light padding).
    if non_pinned.iter().any(|cand| {
        !(cand.has_reason(CandidateReason::ExactKey)
            || cand.has_reason(CandidateReason::DependencyClosure)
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

    // 5. Zero Compressed Units hiding potential multi-hop clues (excluding units already
    //    admitted via compile-time full-text DependencyClosure when total slate tokens fit
    //    comfortably in budget so verbatim hydration already recovers 100% of their raw body).
    let total_slate_tokens_for_gate: usize = state
        .candidate_slate
        .iter()
        .fold(0usize, |acc, c| acc.saturating_add(c.unit.token_count));
    if non_pinned.iter().any(|cand| {
        let covered_by_closure_verbatim = cand.has_reason(CandidateReason::DependencyClosure)
            && total_slate_tokens_for_gate <= budget;
        if covered_by_closure_verbatim {
            return false;
        }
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
    let has_compressed_or_partial_entry = if is_verbatim_detail_question(&query_signals.user_lower)
    {
        let mut selected_count_by_entry = HashMap::<EntryKey, usize>::new();
        for cand in &non_pinned {
            *selected_count_by_entry
                .entry((cand.unit.book_name.clone(), cand.unit.uid))
                .or_insert(0) += 1;
        }
        non_pinned.iter().any(|cand| is_compressed_unit(&cand.unit))
            || selected_count_by_entry
                .iter()
                .any(|(entry_key, &selected_count)| {
                    let total_entry_units = state
                        .raw_units_by_entry
                        .get(entry_key)
                        .map(Vec::len)
                        .unwrap_or(0)
                        .max(
                            state
                                .unit_ids_by_entry
                                .get(entry_key)
                                .map(Vec::len)
                                .unwrap_or(0),
                        );
                    total_entry_units > selected_count
                })
    } else {
        false
    };
    if non_pinned.iter().any(|cand| cand.is_sensory_skill())
        || prose_style_count >= 2
        || has_compressed_or_partial_entry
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

    if closure_ran {
        LocalSufficiencyDecision::Sufficient("local_dependency_closure_complete")
    } else {
        LocalSufficiencyDecision::Sufficient("local_evidence_sufficient")
    }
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
    // All length-free knowledge-gap signals are evaluated strictly on post-dismissal `active_text`.
    let active_text = if query_signals.active_user_text.trim().is_empty()
        && !query_signals.dismissed_clause_lower.is_empty()
    {
        return false;
    } else if query_signals.active_user_text.trim().is_empty() {
        req.user_input.as_str()
    } else {
        query_signals.active_user_text.as_str()
    };

    // Reject empty, pure-punctuation, or pure acknowledgement filler utterances.
    let stripped: String = active_text
        .chars()
        .filter(|&ch| !is_zero_hit_ignored_char(ch))
        .map(|ch| ch.to_ascii_lowercase())
        .collect();
    if stripped.is_empty() || ZERO_HIT_RESCUE_ACK_FILLERS.contains(&stripped.as_str()) {
        return false;
    }

    let user_lower = active_text.to_lowercase();

    // Signal 1: Explicit question or gameplay/rule-check intent (length-free; handles 4-char
    // queries like `"能反击吗？"` without any arbitrary character-count cliffs).
    if active_text.contains('?')
        || active_text.contains('？')
        || contains_any_boundary_cue(&user_lower, ZERO_HIT_RESCUE_INQUIRY_CUES)
    {
        return true;
    }

    // Signal 2: Hash-verified semantic vector proximity attributed strictly to the current
    // turn's `active_text` (`raw cosine >= 0.30`).
    if state.max_active_turn_raw_vector_score.is_finite()
        && state.max_active_turn_raw_vector_score >= ZERO_HIT_RESCUE_MIN_RAW_VECTOR_SCORE
    {
        return true;
    }

    // Signal 3: Specific entity/alias lexical overlap against eligible headers or compiled aliases.
    let eligible_keys: HashSet<(&str, i64)> = eligible_headers
        .iter()
        .map(|h| (h.book_name.as_str(), h.uid))
        .collect();
    let active_norm = normalize_entity_token(active_text);
    let signal_tokens = extract_zero_hit_user_signal_tokens(active_text);

    for alias in &state.compiled_aliases {
        if !eligible_keys.contains(&(alias.book_name.as_str(), alias.uid)) {
            continue;
        }
        if !alias.alias_norm.is_empty() {
            if contains_cjk(&alias.alias_norm) {
                if active_norm.contains(&alias.alias_norm) {
                    return true;
                }
            } else {
                let raw_lower = alias.alias_raw.trim().to_lowercase();
                if !raw_lower.is_empty() && text_contains_dependency_term(&user_lower, &raw_lower) {
                    return true;
                }
            }
        }
        if !signal_tokens.is_empty() {
            let alias_raw_lower = alias.alias_raw.trim().to_lowercase();
            if signal_tokens.iter().any(|tok| {
                text_contains_dependency_term(&alias_raw_lower, tok)
                    || text_contains_dependency_term(&alias.alias_norm, tok)
            }) {
                return true;
            }
        }
    }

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
    /// `(raw_lower, normalized_token)` pairs for specific entity terms.
    specific_terms: Vec<(String, String)>,
    specific_norms_set: HashSet<String>,
    /// `(raw_lower, normalized_token)` pairs for header/key/alias haystacks.
    header_haystacks: Vec<(String, String)>,
}

fn trim_dependency_punctuation(raw: &str) -> &str {
    raw.trim_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                ':' | '：' | '|' | '｜' | '-' | '—' | '·' | '，' | ',' | '。' | '；' | ';' | '、'
            )
    })
}

fn is_specific_dependency_term(raw: &str, state: &IndexedRetrievalState) -> bool {
    let trimmed = trim_dependency_punctuation(raw);
    if trimmed.is_empty()
        || trimmed.contains("<%")
        || trimmed
            .chars()
            .any(|c| matches!(c, '\n' | '\r' | '｜' | '|' | '='))
    {
        return false;
    }

    let term_norm = normalize_entity_token(trimmed);
    if term_norm.is_empty() || term_norm.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }

    let cjk_count = term_norm.chars().filter(|&c| is_cjk_char(c)).count();
    let ascii_alnum_count = term_norm
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .count();
    if cjk_count < 2 && ascii_alnum_count < 4 {
        return false;
    }

    let term_lower = trimmed.to_lowercase();
    if state.total_fg_entries >= 6
        && (state
            .corpus_df
            .get(&term_lower)
            .is_some_and(|&df| df.saturating_mul(10) >= state.total_fg_entries.saturating_mul(3))
            || state.corpus_df.get(&term_norm).is_some_and(|&df| {
                df.saturating_mul(10) >= state.total_fg_entries.saturating_mul(3)
            }))
    {
        return false;
    }

    let df = state
        .corpus_df
        .get(&term_lower)
        .or_else(|| state.corpus_df.get(&term_norm))
        .copied()
        .unwrap_or(1);
    if classify_key(trimmed, df, state.total_fg_entries) != KeyQuality::Specific
        && classify_key(&term_norm, df, state.total_fg_entries) != KeyQuality::Specific
    {
        return false;
    }
    if is_generic_everyday_term(trimmed)
        || is_generic_everyday_term(&term_norm)
        || CJK_STOP_NGRAMS.contains(&term_norm.as_str())
        || ASCII_STOP_WORDS.contains(&term_lower.as_str())
        || ASCII_STOP_WORDS.contains(&term_norm.as_str())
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

fn collect_unloaded_eligible_targets(
    state: &IndexedRetrievalState,
    loaded_entry_keys: &HashSet<(&str, i64)>,
) -> UnloadedEligibleTargets {
    let sensory_manifest_books = collect_sensory_manifest_books(state);

    let mut specific_terms = Vec::<(String, String)>::new();
    let mut specific_norms_set = HashSet::<String>::new();
    let mut header_haystacks = Vec::<(String, String)>::new();
    let mut seen_haystacks = HashSet::<String>::new();

    let mut push_specific = |raw: &str| {
        let trimmed = trim_dependency_punctuation(raw);
        if is_specific_dependency_term(trimmed, state) {
            let norm = normalize_entity_token(trimmed);
            if !norm.is_empty() && specific_norms_set.insert(norm.clone()) {
                specific_terms.push((trimmed.to_lowercase(), norm));
            }
        }
    };
    let mut push_haystack = |raw: &str| {
        let lower = raw.trim().to_lowercase();
        let norm = normalize_entity_token(&lower);
        if !norm.is_empty() && seen_haystacks.insert(norm.clone()) {
            header_haystacks.push((lower, norm));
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
        let trimmed_comment = trim_dependency_punctuation(&stripped_comment);
        if !trimmed_comment.is_empty() && !trimmed_comment.contains("<%") {
            push_haystack(trimmed_comment);
            push_specific(trimmed_comment);
            if let Some(split_idx) = trimmed_comment.find(['｜', '|', '（', '(', '：', ':']) {
                let head = trim_dependency_punctuation(&trimmed_comment[..split_idx]);
                push_specific(head);
            }
        }

        for raw_key in &header.keys {
            for part in split_compound_world_key(raw_key) {
                if is_js_regex_key(part) {
                    continue;
                }
                let trimmed_key = trim_dependency_punctuation(part);
                if !trimmed_key.is_empty() {
                    push_haystack(trimmed_key);
                    push_specific(trimmed_key);
                }
            }
        }
    }

    // Unified alias identity: also include compiled aliases of eligible unloaded entries.
    for alias in &state.compiled_aliases {
        if loaded_entry_keys.contains(&(alias.book_name.as_str(), alias.uid)) {
            continue;
        }
        let key = (alias.book_name.clone(), alias.uid);
        let Some(header) = state.header_by_key.get(&key) else {
            continue;
        };
        if !is_header_eligible_for_agent_discovery(header, state, &sensory_manifest_books) {
            continue;
        }
        if !alias.alias_raw.is_empty() {
            push_haystack(&alias.alias_raw);
            push_specific(&alias.alias_raw);
        }
        if !alias.canonical_name.is_empty() {
            push_haystack(&alias.canonical_name);
            push_specific(&alias.canonical_name);
        }
    }

    UnloadedEligibleTargets {
        specific_terms,
        specific_norms_set,
        header_haystacks,
    }
}

fn matches_unloaded_target(
    target_lower: &str,
    target_norm: &str,
    unloaded: &UnloadedEligibleTargets,
) -> bool {
    if unloaded.specific_norms_set.contains(target_norm) {
        return true;
    }
    if unloaded
        .header_haystacks
        .iter()
        .any(|(hay_lower, hay_norm)| {
            if contains_cjk(target_norm) {
                hay_norm.contains(target_norm)
            } else {
                text_contains_dependency_term(hay_lower, target_lower)
            }
        })
    {
        return true;
    }
    unloaded
        .specific_terms
        .iter()
        .any(|(term_lower, term_norm)| {
            if contains_cjk(term_norm) {
                target_norm.contains(term_norm)
            } else {
                text_contains_dependency_term(target_lower, term_lower)
            }
        })
}

fn has_unresolved_cross_reference_clues(state: &IndexedRetrievalState) -> bool {
    let loaded_entry_keys: HashSet<(&str, i64)> = state
        .candidate_slate
        .iter()
        .map(|c| (c.unit.book_name.as_str(), c.unit.uid))
        .collect();
    let loaded_unit_ids: HashSet<&str> = state
        .candidate_slate
        .iter()
        .map(|c| c.unit.unit_id.as_str())
        .collect();
    let loaded_alias_norms: HashSet<&str> = state
        .compiled_aliases
        .iter()
        .filter(|alias| {
            loaded_entry_keys.contains(&(alias.book_name.as_str(), alias.uid))
                && (alias.unit_id.is_empty() || loaded_unit_ids.contains(alias.unit_id.as_str()))
        })
        .map(|alias| alias.alias_norm.as_str())
        .filter(|norm| !norm.is_empty())
        .collect();
    let unloaded = collect_unloaded_eligible_targets(state, &loaded_entry_keys);

    for source_cand in &state.candidate_slate {
        // 1. Explicit & broadened bracket/quote cross-reference clues.
        let mut refs = extract_bracketed_cross_references_typed(&source_cand.unit.compact_text);
        refs.extend(extract_bracketed_cross_references_typed(
            &source_cand.unit.title,
        ));

        for (term, kind) in refs {
            let term_lower = term.to_lowercase();
            let term_norm = normalize_entity_token(&term);
            if term_norm.is_empty()
                || is_cross_ref_term_covered(
                    &term_lower,
                    &term_norm,
                    source_cand,
                    state,
                    &loaded_entry_keys,
                    &loaded_alias_norms,
                )
            {
                continue;
            }
            match kind {
                CrossRefMarkerKind::Explicit => return true,
                CrossRefMarkerKind::Quoted => {
                    if is_specific_dependency_term(&term, state)
                        && matches_unloaded_target(&term_lower, &term_norm, &unloaded)
                    {
                        return true;
                    }
                }
            }
        }

        // 2. Plain-text unloaded header/key/alias dependency scan (works with zero brackets and
        //    normalizes CJK whitespace variants like `"月蚀 仪式"` -> `"月蚀仪式"`).
        if !unloaded.specific_terms.is_empty() {
            let compact_lower = source_cand.unit.compact_text.to_lowercase();
            let title_lower = source_cand.unit.title.to_lowercase();
            let compact_norm = normalize_entity_token(&source_cand.unit.compact_text);
            let title_norm = normalize_entity_token(&source_cand.unit.title);
            for (term_lower, term_norm) in &unloaded.specific_terms {
                let matched = if contains_cjk(term_norm) {
                    compact_norm.contains(term_norm) || title_norm.contains(term_norm)
                } else {
                    text_contains_dependency_term(&compact_lower, term_lower)
                        || text_contains_dependency_term(&title_lower, term_lower)
                };
                if matched
                    && !is_cross_ref_term_covered(
                        term_lower,
                        term_norm,
                        source_cand,
                        state,
                        &loaded_entry_keys,
                        &loaded_alias_norms,
                    )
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
                    let trimmed = trim_dependency_punctuation(raw_target);
                    if !is_specific_dependency_term(trimmed, state) {
                        continue;
                    }
                    let target_lower = trimmed.to_lowercase();
                    let target_norm = normalize_entity_token(trimmed);
                    if !target_norm.is_empty()
                        && matches_unloaded_target(&target_lower, &target_norm, &unloaded)
                        && !is_cross_ref_term_covered(
                            &target_lower,
                            &target_norm,
                            source_cand,
                            state,
                            &loaded_entry_keys,
                            &loaded_alias_norms,
                        )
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
    let clean_term = normalize_entity_token(term_lower);
    if clean_term.is_empty() {
        return false;
    }

    let heading_prefix = strip_heading_cross_ref_tail(text_lower);
    if is_wrapped_non_leading_ref(heading_prefix, &clean_term)
        || is_wrapped_non_leading_ref(heading_prefix, term_lower.trim())
    {
        return false;
    }

    let clean_prefix = normalize_entity_token(heading_prefix);
    if clean_prefix.is_empty() {
        return false;
    }
    if clean_prefix == clean_term {
        return true;
    }
    clean_prefix
        .strip_prefix(clean_term.as_str())
        .is_some_and(|rest| rest.chars().next().is_some_and(is_heading_delimiter_char))
}

fn is_loaded_heading_identity_match(text_lower: &str, term_lower: &str) -> bool {
    if is_self_heading_match(text_lower, term_lower) {
        return true;
    }
    let clean_term = normalize_entity_token(term_lower);
    if clean_term.is_empty() {
        return false;
    }
    let heading_prefix = strip_heading_cross_ref_tail(text_lower);
    if is_wrapped_non_leading_ref(heading_prefix, &clean_term)
        || is_wrapped_non_leading_ref(heading_prefix, term_lower.trim())
    {
        return false;
    }
    heading_prefix
        .split([':', '：', '|', '｜', '/', '·', '-', '—', '–'])
        .any(|seg| normalize_entity_token(seg) == clean_term)
}

fn is_cross_ref_term_covered(
    term_lower: &str,
    term_norm: &str,
    source_cand: &CandidateEval,
    state: &IndexedRetrievalState,
    loaded_entry_keys: &HashSet<(&str, i64)>,
    loaded_alias_norms: &HashSet<&str>,
) -> bool {
    if term_norm.is_empty() {
        return false;
    }

    // 1. Mention deterministically resolved by local dependency closure whose target is loaded.
    let source_key = (source_cand.unit.book_name.clone(), source_cand.unit.uid);
    if let Some(target_key) = state
        .resolved_closure_mentions
        .get(&(source_key, term_norm.to_string()))
        && loaded_entry_keys.contains(&(target_key.0.as_str(), target_key.1))
    {
        return true;
    }

    // 1b. Mention explicitly suppressed by a compiled Negated / DeprecatedOrSuperseded /
    //     Supersedes edge on this source unit (or entry-level).
    if state.suppressed_closure_mentions.contains(&(
        source_cand.unit.book_name.clone(),
        source_cand.unit.uid,
        source_cand.unit.unit_id.clone(),
        term_norm.to_string(),
    )) || state.suppressed_closure_mentions.contains(&(
        source_cand.unit.book_name.clone(),
        source_cand.unit.uid,
        String::new(),
        term_norm.to_string(),
    )) {
        return true;
    }

    // 2. Single-source-of-truth compiled entity aliases belonging to currently loaded entries.
    if loaded_alias_norms.contains(term_norm) {
        return true;
    }

    // 3. Loaded candidate titles, header comments, and keys via unified `normalize_entity_token`.
    for cand in &state.candidate_slate {
        let is_same_entry = cand.unit.book_name == source_cand.unit.book_name
            && cand.unit.uid == source_cand.unit.uid;

        let title_lower = cand.unit.title.to_lowercase();
        let title_covers = if is_same_entry {
            is_self_heading_match(&title_lower, term_lower)
        } else {
            is_loaded_heading_identity_match(&title_lower, term_lower)
        };
        if title_covers {
            return true;
        }

        let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
        if let Some(header) = state.header_by_key.get(&entry_key) {
            let comment_lower = strip_acu_meta_comment(&header.comment).to_lowercase();
            let comment_covers = if is_same_entry {
                is_self_heading_match(&comment_lower, term_lower)
            } else {
                is_loaded_heading_identity_match(&comment_lower, term_lower)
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
                    let kn = normalize_entity_token(k);
                    !kn.is_empty() && kn == term_norm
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

const MAX_UNCERTAIN_DEPENDENCY_HINTS: usize = 8;
const MAX_UNCERTAIN_DEPENDENCY_HINTS_CHARS: usize = 800;
const UNCERTAIN_HINTS_OPEN_TAG: &str = "<uncertain_dependency_hints>\n";
const UNCERTAIN_HINTS_NOTE: &str = "Search/read hints only — verify via `search_units`/`read_unit_context` before selecting; never treat as admitted evidence.\n";
const UNCERTAIN_HINTS_CLOSE_TAG: &str = "</uncertain_dependency_hints>\n";

fn is_uncertain_hint_eligible(
    hint: &UncertainDependencyHint,
    state: &IndexedRetrievalState,
    sensory_manifest_books: &HashSet<String>,
) -> bool {
    if !hint.edge.confidence.is_finite()
        || !hint.edge.activation_confidence.is_finite()
        || hint.edge.is_suppressed_in_closure()
    {
        return false;
    }
    let target_key = (hint.edge.target_book.clone(), hint.edge.target_uid);
    if !state.book_scope_by_name.contains_key(&target_key.0) {
        return false;
    }
    let Some(header) = state.header_by_key.get(&target_key) else {
        return false;
    };
    is_header_eligible_for_agent_discovery(header, state, sensory_manifest_books)
}

fn sanitize_hint_field(raw: &str, max_chars: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| match c {
            '<' | '>' | '\r' | '\n' => ' ',
            '"' => '\'',
            _ if c.is_control() => ' ',
            _ => c,
        })
        .collect();
    clip_chars(&collapse_whitespace(&cleaned), max_chars)
}

/// Formats validated uncertain/truncated dependency edges into a bounded `<uncertain_dependency_hints>`
/// block for Step 1's static Agent prompt (fail-closed re-verified against live eligibility).
pub(super) fn format_uncertain_dependency_hints(state: &IndexedRetrievalState) -> Option<String> {
    if state.uncertain_dependency_hints.is_empty() {
        return None;
    }
    let sensory_manifest_books = collect_sensory_manifest_books(state);
    let mut eligible: Vec<(&UncertainDependencyHint, &WorldEntryHeader)> = state
        .uncertain_dependency_hints
        .iter()
        .filter_map(|hint| {
            if !is_uncertain_hint_eligible(hint, state, &sensory_manifest_books) {
                return None;
            }
            let target_key = (hint.edge.target_book.clone(), hint.edge.target_uid);
            let header = state.header_by_key.get(&target_key)?;
            Some((hint, header))
        })
        .collect();
    if eligible.is_empty() {
        return None;
    }

    eligible.sort_by(|(a, _), (b, _)| {
        b.edge
            .confidence
            .total_cmp(&a.edge.confidence)
            .then_with(|| {
                b.edge
                    .activation_confidence
                    .total_cmp(&a.edge.activation_confidence)
            })
            .then_with(|| a.edge.target_book.cmp(&b.edge.target_book))
            .then_with(|| a.edge.target_uid.cmp(&b.edge.target_uid))
            .then_with(|| a.edge.target_unit_id.cmp(&b.edge.target_unit_id))
            .then_with(|| a.edge.matched_mention.cmp(&b.edge.matched_mention))
            .then_with(|| a.reason.cmp(b.reason))
    });

    let base_overhead = UNCERTAIN_HINTS_OPEN_TAG.chars().count()
        + UNCERTAIN_HINTS_NOTE.chars().count()
        + UNCERTAIN_HINTS_CLOSE_TAG.chars().count();
    let mut current_chars = base_overhead;
    let mut seen_dedup = HashSet::<(&str, i64, &str, String)>::new();
    let mut lines = String::new();
    let mut included = 0usize;

    for (hint, header) in eligible {
        if included >= MAX_UNCERTAIN_DEPENDENCY_HINTS {
            break;
        }
        let mention_key = collapse_whitespace(&hint.edge.matched_mention).to_lowercase();
        if !seen_dedup.insert((
            hint.edge.target_book.as_str(),
            hint.edge.target_uid,
            hint.edge.target_unit_id.as_str(),
            mention_key,
        )) {
            continue;
        }

        let mention = sanitize_hint_field(&hint.edge.matched_mention, 28);
        let book = sanitize_hint_field(&hint.edge.target_book, 32);
        let comment_raw = strip_acu_meta_comment(&header.comment);
        let title = if comment_raw.contains("<%") || has_dynamic_ejs_logic(&comment_raw) {
            "[dynamic]".to_string()
        } else {
            let cleaned = sanitize_hint_field(&comment_raw, 32);
            if cleaned.is_empty() {
                "-".to_string()
            } else {
                cleaned
            }
        };
        let target_unit = sanitize_hint_field(&hint.edge.target_unit_id, 48);
        let target_unit_part = if target_unit.is_empty() {
            String::new()
        } else {
            format!(" | target_unit_id={target_unit}")
        };
        let condition = sanitize_hint_field(&hint.edge.activation_condition, 36);
        let condition_part = if condition.is_empty() {
            String::new()
        } else {
            format!(" | condition=\"{condition}\"")
        };
        let line = format!(
            "- mention=\"{mention}\" -> {book}#{} ({title}) | rel={} | polarity={} | entity_conf={:.2} | act_conf={:.2}{target_unit_part}{condition_part} | reason={}\n",
            hint.edge.target_uid,
            hint.edge.relation.as_str(),
            hint.edge.polarity.as_str(),
            hint.edge.confidence.clamp(0.0, 1.0),
            hint.edge.activation_confidence.clamp(0.0, 1.0),
            hint.reason,
        );
        let line_chars = line.chars().count();
        if current_chars.saturating_add(line_chars) > MAX_UNCERTAIN_DEPENDENCY_HINTS_CHARS {
            if included == 0 {
                let budget_left = MAX_UNCERTAIN_DEPENDENCY_HINTS_CHARS
                    .saturating_sub(current_chars)
                    .saturating_sub(1);
                if budget_left > 0 {
                    lines.push_str(&clip_chars(line.trim_end_matches('\n'), budget_left));
                    lines.push('\n');
                    included += 1;
                }
            }
            break;
        }
        current_chars = current_chars.saturating_add(line_chars);
        lines.push_str(&line);
        included += 1;
    }

    if included == 0 {
        return None;
    }

    let out = format!(
        "{UNCERTAIN_HINTS_OPEN_TAG}{UNCERTAIN_HINTS_NOTE}{lines}{UNCERTAIN_HINTS_CLOSE_TAG}"
    );
    debug_assert!(
        out.chars().count() <= MAX_UNCERTAIN_DEPENDENCY_HINTS_CHARS,
        "uncertain dependency hints exceeded hard char cap: {} > {}",
        out.chars().count(),
        MAX_UNCERTAIN_DEPENDENCY_HINTS_CHARS
    );
    Some(out)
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
    if let Some(hints_block) = format_uncertain_dependency_hints(state) {
        base_user_prompt.push_str(&hints_block);
    }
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
#[path = "agent_tests.rs"]
mod tests;
