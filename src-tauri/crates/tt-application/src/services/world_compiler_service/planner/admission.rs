//! Step 2 Planned Reconstruction (LLM Reconstructor & deterministic planner), canonical slot
//! routing, admission invariants, atomic mechanics closure, Step 3 dynamic EJS runtime evaluation
//! & non-contradictory guard, 1-hop RLM verbatim closure, and `<scene_brief>` section synthesis.

use std::collections::{HashMap, HashSet};

use serde::Deserialize;

use crate::errors::ApplicationError;
use tt_domain::models::world_info::compiler::{
    BriefItem, CompiledBookManifest, CompiledUnit, EntryAudience, EntrySemanticRole,
    PlannedBriefSections, RenderedSceneBrief, UnitKind, detect_entry_role_and_audience,
    has_dynamic_ejs_logic, render_scene_brief,
};
use tt_domain::models::world_info::distill::{
    estimate_tokens_fast, sha256_hex, truncate_to_token_budget,
};
use tt_domain::models::world_info::{WorldBookScope, WorldEntry};

use super::super::WorldCompilerService;
use super::super::extract_json_object_str;
use super::super::llm_client::{CompilerLlmRequest, sanitize_text_for_log};
use super::super::offline_compiler::effective_entry_sha256;
use super::retrieval::{
    AuthoritativeExclusivityIndex, BASE_CANDIDATE_SLATE_CAP, CandidateEval, CandidateReason,
    EntryKey, book_scope_priority, has_turn_relevance_evidence, is_gameplay_mechanics_unit,
    is_global_gated_non_contract_skill, is_large_constant_non_contract, is_pinned_turn_contract,
    is_style_rule_unit, is_turn_contract_unit, passes_global_non_contract_skill_gate,
};
use super::signals::{
    CHARACTER_CUES, QuerySignals, collapse_whitespace, contains_any_cue,
    is_verbatim_detail_question,
};
use super::{
    BriefTokenCount, PlannedWorldContextRequest, WorldCompilerTurnTrace, WorldEntryRuntimeEvaluator,
};

const MAX_CONVERGENCE_ITERS: usize = 16;
/// Short-card atomic structural thresholds (do NOT truncate any content; only decide whether
/// a compact multi-unit mechanics rulebook merges into one whole-entry atomic group instead of
/// per-module atomic groups).
const COMPACT_ATOMIC_MECHANICS_MAX_UNITS: usize = 4;
const COMPACT_ATOMIC_MECHANICS_MAX_TOKENS: usize = 1200;
/// Infrastructure resource safety guard against runaway dynamic EJS runtime outputs (OOM
/// protection, NOT a content-truncation policy: oversized dynamic outputs are rejected
/// atomically with transaction rollback).
const MAX_DYNAMIC_EJS_RUNTIME_BYTES: usize = 512 * 1024;
const VERBATIM_COMPRESSION_GAP_TOKENS: usize = 80;
const MECHANICS_VERBATIM_COMPRESSION_GAP_TOKENS: usize = 35;
pub(super) const RECONSTRUCTOR_MAX_TOKENS: u32 = 1400;
pub(super) const MAX_ROUTER_LOOKUP_QUERIES: usize = 3;
const MAX_ROUTER_LOOKUP_QUERY_CHARS: usize = 64;
pub(super) const DIAGNOSTIC_PREVIEW_MAX_CHARS: usize = 80;
pub(super) const DYNAMIC_EJS_RUNTIME_MARKER: &str = "[动态 EJS 模板：需运行时按当前状态求值]";
const TOKENIZER_FALLBACK_DIAGNOSTIC: &str = "planner tokenizer_unavailable_fallback: using conservative 15% safety margin on estimated token count";

#[derive(Debug, Default)]
pub(super) struct ReconstructionPlan {
    pub(super) selected_world_facts: Vec<String>,
    pub(super) selected_characters: Vec<String>,
    pub(super) selected_skills: Vec<String>,
    pub(super) selected_references: Vec<String>,
    pub(super) need_verbatim_spans: Vec<String>,
    pub(super) lookup_queries: Vec<String>,
    pub(super) synthesized_craft_and_rules: Option<String>,
    pub(super) rejected_false_positives: Vec<(String, String)>,
    pub(super) reconstructor_rejected_ids: HashSet<String>,
}

#[derive(Debug, Deserialize)]
struct LlmReconstructorOutput {
    #[serde(default)]
    rejected_false_positives: Vec<LlmRejectedItem>,
    #[serde(default)]
    selected_world_facts: Vec<String>,
    #[serde(default)]
    selected_characters: Vec<String>,
    #[serde(default)]
    selected_skills: Vec<String>,
    #[serde(default)]
    selected_references: Vec<String>,
    #[serde(default)]
    need_verbatim_spans: Vec<String>,
    #[serde(default)]
    lookup_queries: Vec<String>,
    #[serde(default)]
    synthesized_craft_and_rules: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum LlmRejectedItem {
    Detailed {
        #[serde(default)]
        unit_id: String,
        #[serde(default)]
        reason: String,
    },
    Plain(String),
}

pub(super) const RECONSTRUCTOR_CORE_RULES: &str = concat!(
    "1. 【辨识记忆过滤器】\n",
    "   - 严密审查标记为 `AMBIGUOUS_KEY_QUARANTINED` 的候选，主动拦截假阳性（如日常词误触角色名或无关感官书）。\n",
    "   - 将被拦截的假阳性 unit_id 写入紧凑数组 `rejected_false_positives`: [\"unit_id\", ...]。\n",
    "2. 【精准分槽选取】\n",
    "   - 标记为 `CONSTANT` 的候选是用户启用的常驻蓝灯条目：若对当前回合的叙事/规则/设定有效应主动保留，若明显无关则可省略省 Token。\n",
    "   - `selected_world_facts`: 当前场景真正需要的世界事实/势力/地点 unit_id。\n",
    "   - `selected_characters`: 当前在场、被提及或通过隐喻/联想指向的角色 unit_id。\n",
    "   - `selected_skills`: 适用于本回合的规则/玩法/文风 unit_id。\n",
    "     * 同一非空 `grp` 严格最多选 1 个条目（默认 `skill:sensory_craft` 为同书互斥：跨书只能选 1 本引擎，同书核心总纲与情境模块可协同）！\n",
    "     * 固定高优 `turn_contract` 契约已由系统自动置顶保底；若候选中出现动态触发的 `turn_contract`，默认保留放入 `selected_skills`！\n",
    "     * 当用户行为隐式触发新奇玩法/判定机制（即使未提规则名）时，必须把对应 `gameplay_mechanics` 的 `unit_id` 放入 `selected_skills`！\n",
    "     * 普通日常场景严禁放行无关的 `sensory_craft` 感官刷屏；仅在当前场景明确聚焦某本感官引擎书时，从该书中选取其核心总纲 + 对应情境模块（禁止跨书混选竞品感官引擎）！\n",
    "   - `selected_references`: 当前需要查询的百科/参考资料 unit_id。\n",
    "3. 【1-Hop RLM 原子回源 (`need_verbatim_spans`)】\n",
    "   - 当用户追问具体细节、编号、铭文、台词、数值、装备细项或精确规则，且候选带 `COMPRESSED` 或 `raw=<N>t` 显著大于摘要时，把该 `unit_id` 放入 `need_verbatim_spans`。\n",
    "4. 【纯文风合并 (`synthesized_craft_and_rules`)】\n",
    "   - 严禁用 `synthesized_craft_and_rules` 概括、压缩或替代任何 `turn_contract` 或 `gameplay_mechanics` 规则！相关契约与玩法规则必须把 `unit_id` 放进 `selected_skills` 以便原文/完整注入。\n",
    "   - 仅当选中了 2 条及以上纯文风/笔法指令（`prose_style`/`prose_backbone`）且无需回源时，才可将纯文风合并为一段无冲突指导；其余情况一律留 null。\n",
    "5. 【1-Hop 按需补查 (`lookup_queries`)】\n",
    "   - 可选，最多 3 条简短查询词：仅当某个已选规则/设定引用了当前候选池里缺失的实体、道具、组织或概念（1-hop 跨条目依赖）时填入查询词数组，例如 \"lookup_queries\": [\"Mon3tr\"]；常规已齐备的回合留空数组 []。\n"
);

pub(super) fn build_reconstructor_user_prompt(
    req: &PlannedWorldContextRequest,
    manifests: &[CompiledBookManifest],
    slate: &[CandidateEval],
    book_scope_by_name: &HashMap<String, WorldBookScope>,
) -> String {
    let mut prompt = String::with_capacity(2048);

    if !manifests.is_empty() {
        prompt.push_str("BOOKS:\n");
        for m in manifests {
            let line = format!(
                "{} [{}]: {}",
                collapse_whitespace(&m.book_name),
                collapse_whitespace(&m.book_role),
                collapse_whitespace(&m.domain_summary)
            );
            prompt.push_str("- ");
            prompt.push_str(&truncate_to_token_budget(&line, 45));
            prompt.push('\n');
        }
    }

    if !req.active_anchors.is_empty() {
        let anchors: Vec<String> = req
            .active_anchors
            .iter()
            .map(|a| collapse_whitespace(a))
            .filter(|a| !a.is_empty())
            .take(8)
            .collect();
        if !anchors.is_empty() {
            prompt.push_str("ANCHORS: ");
            prompt.push_str(&anchors.join(", "));
            prompt.push('\n');
        }
    }

    let recent_turns: Vec<&(String, String)> = req
        .chat_history
        .iter()
        .rev()
        .take(2)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    if !recent_turns.is_empty() {
        prompt.push_str("RECENT:\n");
        for (role, content) in recent_turns {
            let clipped = truncate_to_token_budget(&collapse_whitespace(content), 120);
            prompt.push_str("- ");
            prompt.push_str(role.trim());
            prompt.push_str(": ");
            prompt.push_str(&clipped);
            prompt.push('\n');
        }
    }

    prompt.push_str("USER: ");
    prompt.push_str(&collapse_whitespace(&req.user_input));
    prompt.push('\n');

    // Exclude deterministic `pinned_turn_contract` units from the Reconstructor prompt;
    // Rust deterministically pins and emits them in top-primacy `<mandatory_constraints>`.
    let filtered_slate: Vec<&CandidateEval> = slate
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

    prompt.push_str(&format!("CANDIDATES ({}):\n", filtered_slate.len()));
    for eval in filtered_slate {
        let grp = if eval.unit.exclusive_group.is_empty() {
            "none"
        } else {
            eval.unit.exclusive_group.as_str()
        };

        let mut flags: Vec<String> = eval.reasons.iter().map(|r| r.tag().to_string()).collect();
        if eval.source_constant {
            flags.push("CONSTANT".to_string());
        }
        if !eval.matched_ambiguous_keys.is_empty() {
            flags.push(format!("amb=[{}]", eval.matched_ambiguous_keys.join(",")));
        }
        if is_compressed_unit(&eval.unit)
            || ((is_gameplay_mechanics_unit(&eval.unit) || is_turn_contract_unit(&eval.unit))
                && is_compressed_mechanics_unit(&eval.unit))
        {
            flags.push("COMPRESSED".to_string());
        }
        let flags_str = if flags.is_empty() {
            "-".to_string()
        } else {
            flags.join(",")
        };

        let title = truncate_to_token_budget(&collapse_whitespace(&eval.unit.title), 24);
        let cond =
            truncate_to_token_budget(&collapse_whitespace(&eval.unit.activation_condition), 40);

        let book_lower = eval.unit.book_name.trim().to_lowercase();
        let hints_list: Vec<String> = eval
            .entry
            .disambiguation_hints
            .iter()
            .map(|h| collapse_whitespace(h))
            .filter(|h| {
                let l = h.to_lowercase();
                !h.is_empty()
                    && (book_lower.is_empty() || (l != book_lower && !book_lower.contains(&l)))
            })
            .take(4)
            .collect();
        let hints_str = if hints_list.is_empty() {
            "-".to_string()
        } else {
            hints_list.join(",")
        };

        let intents_list: Vec<String> = eval
            .unit
            .trigger_intents
            .iter()
            .map(|i| collapse_whitespace(i))
            .filter(|i| !i.is_empty())
            .take(4)
            .collect();
        let intents_str = if intents_list.is_empty() {
            "-".to_string()
        } else {
            intents_list.join(",")
        };

        let summary_budget =
            if is_gameplay_mechanics_unit(&eval.unit) || is_turn_contract_unit(&eval.unit) {
                100
            } else {
                75
            };
        let summary = truncate_to_token_budget(
            &collapse_whitespace(&eval.unit.compact_text),
            summary_budget,
        );

        prompt.push_str(&format!(
            "[{}] {}/{}/{} grp={} raw={}t | flags={} | title={} | cond={} | hints={} | intents={} | summary={}\n",
            eval.unit.unit_id,
            eval.unit.unit_kind.as_str(),
            eval.unit.facet,
            eval.unit.domain_slot,
            grp,
            eval.unit.token_count,
            flags_str,
            title,
            cond,
            hints_str,
            intents_str,
            summary,
        ));
    }

    prompt
}

pub(super) fn build_reconstructor_llm_request(
    req: &PlannedWorldContextRequest,
    manifests: &[CompiledBookManifest],
    slate: &[CandidateEval],
    book_scope_by_name: &HashMap<String, WorldBookScope>,
) -> CompilerLlmRequest {
    let system_prompt = format!(
        concat!(
            "你是 WorldCompiler 的 Planned Reconstructor（场景规划重构器）。",
            "你的职责是在把世界书注入写作模型之前做精准筛选、去噪与按需回源。\n",
            "严格遵循以下 5 条规则并仅输出单个紧凑合法 JSON 对象（禁止任何额外说明文字）：\n",
            "{}",
            "输出 JSON Schema:\n",
            "{{\"rejected_false_positives\":[\"unit_id\"],",
            "\"selected_world_facts\":[\"...\"],\"selected_characters\":[\"...\"],",
            "\"selected_skills\":[\"...\"],\"selected_references\":[\"...\"],",
            "\"need_verbatim_spans\":[\"...\"],\"lookup_queries\":[],\"synthesized_craft_and_rules\":null}}"
        ),
        RECONSTRUCTOR_CORE_RULES,
    );

    CompilerLlmRequest {
        system_prompt,
        user_prompt: build_reconstructor_user_prompt(req, manifests, slate, book_scope_by_name),
        followup_messages: Vec::new(),
        max_tokens: RECONSTRUCTOR_MAX_TOKENS,
        temperature: 0.0,
        json_mode: true,
    }
}

pub(super) fn parse_reconstructor_plan(
    raw_text: &str,
    completion_tokens: usize,
    slate: &[CandidateEval],
    diagnostics: &mut Vec<String>,
) -> Option<ReconstructionPlan> {
    let json_str = match extract_json_object_str(raw_text) {
        Some(s) => s,
        None => {
            let preview = safe_response_preview(raw_text, DIAGNOSTIC_PREVIEW_MAX_CHARS);
            diagnostics.push(format!(
                "planner llm_reconstructor_parse_error (completion_tokens={completion_tokens}): missing JSON object; preview=\"{preview}\""
            ));
            return None;
        }
    };

    let parsed: LlmReconstructorOutput = match serde_json::from_str(json_str) {
        Ok(v) => v,
        Err(err) => {
            let preview = safe_response_preview(raw_text, DIAGNOSTIC_PREVIEW_MAX_CHARS);
            let safe_err = sanitize_text_for_log(&err.to_string());
            diagnostics.push(format!(
                "planner llm_reconstructor_parse_error (completion_tokens={completion_tokens}): invalid JSON: {safe_err}; preview=\"{preview}\""
            ));
            return None;
        }
    };

    let valid_ids: HashSet<&str> = slate.iter().map(|c| c.unit.unit_id.as_str()).collect();
    let filter_valid = |ids: Vec<String>| -> Vec<String> {
        let mut seen = HashSet::new();
        ids.into_iter()
            .filter_map(|id| {
                let t = id.trim().to_string();
                (valid_ids.contains(t.as_str()) && seen.insert(t.clone())).then_some(t)
            })
            .collect()
    };

    let selected_world_facts = filter_valid(parsed.selected_world_facts);
    let selected_characters = filter_valid(parsed.selected_characters);
    let selected_skills = filter_valid(parsed.selected_skills);
    let selected_references = filter_valid(parsed.selected_references);
    let need_verbatim_spans = filter_valid(parsed.need_verbatim_spans);

    let selected_all: HashSet<&str> = selected_world_facts
        .iter()
        .chain(selected_characters.iter())
        .chain(selected_skills.iter())
        .chain(selected_references.iter())
        .map(String::as_str)
        .collect();

    let mut rejected = Vec::<(String, String)>::new();
    let mut rejected_seen = HashSet::<String>::new();
    let mut reconstructor_rejected_ids = HashSet::<String>::new();
    for item in parsed.rejected_false_positives {
        let (uid, reason) = match item {
            LlmRejectedItem::Detailed { unit_id, reason } => (
                unit_id.trim().to_string(),
                if reason.trim().is_empty() {
                    "rejected_by_reconstructor".to_string()
                } else {
                    reason.trim().to_string()
                },
            ),
            LlmRejectedItem::Plain(unit_id) => (
                unit_id.trim().to_string(),
                "rejected_by_reconstructor".to_string(),
            ),
        };
        if valid_ids.contains(uid.as_str())
            && !selected_all.contains(uid.as_str())
            && rejected_seen.insert(uid.clone())
        {
            reconstructor_rejected_ids.insert(uid.clone());
            rejected.push((uid, reason));
        }
    }

    for cand in slate {
        if cand.is_quarantined_ambiguous()
            && !selected_all.contains(cand.unit.unit_id.as_str())
            && rejected_seen.insert(cand.unit.unit_id.clone())
        {
            rejected.push((
                cand.unit.unit_id.clone(),
                format!(
                    "quarantined_ambiguous_key_not_admitted: {:?}",
                    cand.matched_ambiguous_keys
                ),
            ));
        }
    }

    let synthesized_craft_and_rules = parsed
        .synthesized_craft_and_rules
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut lookup_queries = Vec::<String>::new();
    let mut seen_lookup_queries = HashSet::<String>::new();
    for raw_query in parsed.lookup_queries {
        let trimmed = raw_query.trim();
        let clipped: String = trimmed
            .chars()
            .take(MAX_ROUTER_LOOKUP_QUERY_CHARS)
            .collect();
        let normalized = clipped.trim();
        if normalized.chars().count() < 2 {
            continue;
        }
        if seen_lookup_queries.insert(normalized.to_lowercase()) {
            lookup_queries.push(normalized.to_string());
            if lookup_queries.len() >= MAX_ROUTER_LOOKUP_QUERIES {
                break;
            }
        }
    }

    Some(ReconstructionPlan {
        selected_world_facts,
        selected_characters,
        selected_skills,
        selected_references,
        need_verbatim_spans,
        lookup_queries,
        synthesized_craft_and_rules,
        rejected_false_positives: rejected,
        reconstructor_rejected_ids,
    })
}

pub(super) fn plan_deterministically(
    slate: &[CandidateEval],
    focused_sensory_books: &HashSet<String>,
) -> ReconstructionPlan {
    let mut plan = ReconstructionPlan::default();
    let mut admitted_constant_prose_style = false;

    let mut top_non_skill_score = 0.0_f32;
    let mut has_exact_key_non_skill = false;
    let mut low_score_peripheral_count = 0usize;
    let mut contract_ref_bracket_targets = Vec::<(String, String, f32)>::new();
    for cand in slate {
        if cand.unit.unit_kind == UnitKind::SkillDirective {
            continue;
        }
        if is_candidate_admissible(cand, focused_sensory_books).is_err() {
            continue;
        }
        if cand.source_contract_referenced
            && let Some((cat, target)) = parse_leading_bracket_target(&cand.unit.title)
        {
            contract_ref_bracket_targets.push((cat, target, cand.score));
        }
        if cand.has_reason(CandidateReason::ExactKey) || cand.source_contract_referenced {
            has_exact_key_non_skill = true;
        } else if !cand.source_mandatory_active
            && !cand.source_contract_referenced
            && !focused_sensory_books.contains(&cand.unit.book_name)
            && cand.score < 0.75
            && cand.lexical_evidence < 0.75
            && cand.ppr_score < 0.02
        {
            low_score_peripheral_count += 1;
        }
        if cand.score.is_finite() {
            top_non_skill_score = top_non_skill_score.max(cand.score);
        }
    }
    let has_strong_primary_focus = has_exact_key_non_skill || top_non_skill_score >= 2.0;
    let suppress_weak_peripheral_noise = slate.len() > BASE_CANDIDATE_SLATE_CAP
        || (has_strong_primary_focus && (slate.len() >= 6 || low_score_peripheral_count >= 3));
    let relative_lexical_floor = if has_exact_key_non_skill {
        (top_non_skill_score * 0.62).max(1.5)
    } else if top_non_skill_score >= 2.5 {
        (top_non_skill_score * 0.52).max(1.1)
    } else {
        0.9
    };

    for cand in slate {
        if cand.source_mandatory_active {
            push_to_canonical_slot(&mut plan, cand);
            continue;
        }

        if cand.is_quarantined_ambiguous() {
            let corroborated = cand.corroborating_hint_hits >= 1 || cand.ppr_score >= 0.08;
            if !corroborated {
                plan.rejected_false_positives.push((
                    cand.unit.unit_id.clone(),
                    format!(
                        "ambiguous_key_rejected_without_corroboration: {:?}",
                        cand.matched_ambiguous_keys
                    ),
                ));
                continue;
            }
        }

        let book_focused_sensory = focused_sensory_books.contains(&cand.unit.book_name);
        if cand.is_sensory_skill()
            && (!book_focused_sensory
                || (cand.lexical_evidence < 1.0 && !cand.has_reason(CandidateReason::ExactKey)))
        {
            plan.rejected_false_positives.push((
                cand.unit.unit_id.clone(),
                "sensory_craft_suppressed_in_ordinary_scene".to_string(),
            ));
            continue;
        }

        if !passes_global_non_contract_skill_gate(cand) {
            plan.rejected_false_positives.push((
                cand.unit.unit_id.clone(),
                "global_skill_relevance_gate_enforced".to_string(),
            ));
            continue;
        }

        // Contract-referenced targets that pass ALL normal admission gates (sensory focus,
        // global non-contract skill gate, and ambiguous-key quarantine) receive high-priority
        // admission without bypassing any gate.
        if cand.source_contract_referenced
            && is_candidate_admissible(cand, focused_sensory_books).is_ok()
        {
            push_to_canonical_slot(&mut plan, cand);
            continue;
        }

        if cand.unit.unit_kind == UnitKind::SkillDirective {
            let is_mechanics = is_gameplay_mechanics_unit(&cand.unit);
            let is_prose = is_style_rule_unit(&cand.unit);

            let should_admit = if is_global_gated_non_contract_skill(cand)
                || cand.has_reason(CandidateReason::ExactKey)
                || cand.has_reason(CandidateReason::DependencyClosure)
                || cand.lexical_evidence >= 0.9
                || cand.ppr_score >= 0.05
            {
                true
            } else if is_prose && cand.source_constant && !admitted_constant_prose_style {
                admitted_constant_prose_style = true;
                true
            } else {
                is_mechanics && cand.lexical_evidence >= 0.55
            };

            if !should_admit {
                continue;
            }

            plan.selected_skills.push(cand.unit.unit_id.clone());
            continue;
        }

        // Suppress shorter `[Category]:Target` prefix siblings (e.g. `[角色]:青岚`) shadowed by
        // an admitted strictly-longer contract-referenced target (e.g. `[角色]:青岚雪`) when the
        // shorter sibling has no independent ExactKey, contract link, or anchor activation (even
        // if CJK substring matching on `青岚雪` incidentally grazed FTS/overlap/PPR entity seeds).
        if !contract_ref_bracket_targets.is_empty()
            && !cand.has_reason(CandidateReason::ExactKey)
            && !cand.has_reason(CandidateReason::DependencyClosure)
            && !cand.has_anchor_overlap
            && let Some((cand_cat, cand_target)) = parse_leading_bracket_target(&cand.unit.title)
            && is_shadowed_by_longer_bracket_target(
                &cand_cat,
                &cand_target,
                cand.score,
                &contract_ref_bracket_targets,
            )
        {
            continue;
        }

        // Restraint filter for weak peripheral noise under large slates or when a clear
        // primary focus already exists: avoid filling generous budgets with unrelated low-score
        // entities, organizations, or background entries lacking ExactKey / strong evidence
        // (including everyday-word FTS grazers on small constant background entries).
        if suppress_weak_peripheral_noise
            && !cand.has_reason(CandidateReason::ExactKey)
            && !cand.has_reason(CandidateReason::DependencyClosure)
            && !book_focused_sensory
            && !cand.has_anchor_overlap
            && cand.ppr_score < 0.02
            && ((cand.score < 0.75 && cand.lexical_evidence < 0.75)
                || (!cand.has_strong_specific_lexical_evidence
                    && cand.score < relative_lexical_floor))
        {
            continue;
        }

        let strong_lexical = (cand.multi_facet_converged || cand.lexical_evidence >= 0.9)
            && cand.score >= relative_lexical_floor;
        // Constant reference knowledge (blue-light encyclopedias/handbooks) and large constant
        // non-contract entries require genuine turn relevance instead of unconditional baseline
        // admission in unrelated scenes.
        let constant_requires_turn_relevance =
            is_large_constant_non_contract(cand) || cand.unit.unit_kind == UnitKind::ReferenceFact;
        let constant_baseline_ok = cand.source_constant
            && cand.score >= 0.35
            && (!constant_requires_turn_relevance || has_turn_relevance_evidence(cand));
        let relevant = cand.has_reason(CandidateReason::ExactKey)
            || cand.has_reason(CandidateReason::DependencyClosure)
            || strong_lexical
            || cand.ppr_score >= 0.04
            || constant_baseline_ok;

        if !relevant {
            continue;
        }

        push_to_canonical_slot(&mut plan, cand);
    }

    plan
}

fn parse_leading_bracket_target(title: &str) -> Option<(String, String)> {
    let trimmed = title.trim_start();
    let open_ch = trimmed.chars().next()?;
    let close_ch = match open_ch {
        '[' => ']',
        '【' => '】',
        _ => return None,
    };
    let after_open = open_ch.len_utf8();
    let close_rel = trimmed[after_open..].find(close_ch)?;
    let category = trimmed[after_open..after_open + close_rel].trim();
    if category.is_empty() || category.chars().any(char::is_whitespace) {
        return None;
    }
    let after_close = after_open + close_rel + close_ch.len_utf8();
    let after_colon = trimmed[after_close..]
        .trim_start()
        .strip_prefix(':')
        .or_else(|| trimmed[after_close..].trim_start().strip_prefix('：'))?
        .trim_start();
    let target_end = after_colon
        .find(|c: char| {
            matches!(
                c,
                '\n' | '\r' | '，' | ',' | '。' | '·' | '|' | '/' | '(' | '（' | '[' | '【'
            )
        })
        .unwrap_or(after_colon.len());
    let target = after_colon[..target_end].trim();
    if target.chars().count() < 2 {
        return None;
    }
    Some((category.to_lowercase(), target.to_lowercase()))
}

fn is_shadowed_by_longer_bracket_target(
    cand_cat: &str,
    cand_target: &str,
    cand_score: f32,
    longer_targets: &[(String, String, f32)],
) -> bool {
    longer_targets
        .iter()
        .any(|(ref_cat, ref_target, ref_score)| {
            if ref_cat != cand_cat
                || ref_target.len() <= cand_target.len()
                || cand_score >= *ref_score
            {
                return false;
            }
            let Some(after_prefix) = ref_target.strip_prefix(cand_target) else {
                return false;
            };
            after_prefix.chars().next().is_some_and(|ch| {
                !ch.is_whitespace()
                    && (ch.is_ascii_alphanumeric()
                        || ch == '_'
                        || matches!(ch as u32, 0x4E00..=0x9FFF | 0x3400..=0x4DBF | 0xF900..=0xFAFF))
            })
        })
}

pub(super) fn push_to_canonical_slot(plan: &mut ReconstructionPlan, cand: &CandidateEval) {
    let uid = cand.unit.unit_id.clone();
    if is_gameplay_mechanics_unit(&cand.unit)
        || is_turn_contract_unit(&cand.unit)
        || cand.unit.unit_kind == UnitKind::SkillDirective
    {
        plan.selected_skills.push(uid);
    } else {
        match cand.unit.unit_kind {
            UnitKind::ReferenceFact => plan.selected_references.push(uid),
            UnitKind::EntityFacet if is_character_unit(cand) => plan.selected_characters.push(uid),
            UnitKind::EntityFacet => plan.selected_world_facts.push(uid),
            UnitKind::SkillDirective => plan.selected_skills.push(uid),
        }
    }
}

pub(super) fn is_character_unit(cand: &CandidateEval) -> bool {
    if matches!(
        cand.unit.facet.as_str(),
        "appearance" | "outfit" | "personality" | "voice" | "abilities" | "relationships"
    ) {
        return true;
    }
    if cand.entry.role_kind == EntrySemanticRole::DeclarativeEntity {
        let combined = format!(
            "{} {} {}",
            cand.unit.title, cand.entry.core_card, cand.unit.compact_text
        )
        .to_lowercase();
        if contains_any_cue(&combined, CHARACTER_CUES) {
            return true;
        }
    }
    false
}

pub(super) fn is_candidate_admissible(
    cand: &CandidateEval,
    focused_sensory_books: &HashSet<String>,
) -> Result<(), (&'static str, &'static str)> {
    if cand.source_mandatory_active {
        return Ok(());
    }
    // `source_contract_referenced` is intentionally NOT granted unconditional gate bypass here:
    // contract references must still satisfy sensory-focus, global non-contract skill, and
    // ambiguous-key quarantine gates.

    let book_focused = focused_sensory_books.contains(&cand.unit.book_name);
    if cand.is_sensory_skill() && !book_focused {
        return Err((
            "sensory_craft_suppressed_in_ordinary_scene",
            "sensory_craft_gate_enforced",
        ));
    }

    if !passes_global_non_contract_skill_gate(cand) {
        return Err((
            "global_skill_relevance_gate_enforced",
            "global_skill_relevance_gate_enforced",
        ));
    }

    if cand.is_quarantined_ambiguous() {
        let corroborated = cand.corroborating_hint_hits >= 1
            || cand.ppr_score >= 0.08
            || (book_focused && cand.is_sensory_skill() && cand.lexical_evidence >= 1.0);
        if !corroborated {
            return Err((
                "ambiguous_key_quarantine_enforced",
                "ambiguous_key_quarantine_enforced",
            ));
        }
    }

    Ok(())
}

fn route_plan_slots_canonically(
    plan: &mut ReconstructionPlan,
    candidates: &HashMap<String, CandidateEval>,
    diagnostics: &mut Vec<String>,
) {
    let orig_skills = std::mem::take(&mut plan.selected_skills);
    let orig_world_facts = std::mem::take(&mut plan.selected_world_facts);
    let orig_characters = std::mem::take(&mut plan.selected_characters);
    let orig_references = std::mem::take(&mut plan.selected_references);

    let mut skills = Vec::with_capacity(orig_skills.len());
    let mut world_facts = Vec::with_capacity(orig_world_facts.len());
    let mut characters = Vec::with_capacity(orig_characters.len());
    let mut references = Vec::with_capacity(orig_references.len());

    let mut rerouted_skills = Vec::<String>::new();
    let mut rerouted_world_facts = Vec::<String>::new();
    let mut rerouted_characters = Vec::<String>::new();
    let mut rerouted_references = Vec::<String>::new();

    for uid in orig_skills {
        let Some(cand) = candidates.get(&uid) else {
            continue;
        };
        if is_gameplay_mechanics_unit(&cand.unit)
            || is_turn_contract_unit(&cand.unit)
            || cand.unit.unit_kind == UnitKind::SkillDirective
        {
            skills.push(uid);
        } else {
            match cand.unit.unit_kind {
                UnitKind::ReferenceFact => {
                    diagnostics.push(format!(
                        "planner canonical_slot_rerouted: {uid} (selected_skills -> selected_references)"
                    ));
                    rerouted_references.push(uid);
                }
                UnitKind::EntityFacet if is_character_unit(cand) => {
                    diagnostics.push(format!(
                        "planner canonical_slot_rerouted: {uid} (selected_skills -> selected_characters)"
                    ));
                    rerouted_characters.push(uid);
                }
                UnitKind::EntityFacet => {
                    diagnostics.push(format!(
                        "planner canonical_slot_rerouted: {uid} (selected_skills -> selected_world_facts)"
                    ));
                    rerouted_world_facts.push(uid);
                }
                UnitKind::SkillDirective => skills.push(uid),
            }
        }
    }

    let mut route_non_skill_slot = |slot_name: &str, orig: Vec<String>, dest: &mut Vec<String>| {
        for uid in orig {
            let Some(cand) = candidates.get(&uid) else {
                continue;
            };
            if is_gameplay_mechanics_unit(&cand.unit)
                || is_turn_contract_unit(&cand.unit)
                || cand.unit.unit_kind == UnitKind::SkillDirective
            {
                diagnostics.push(format!(
                    "planner canonical_slot_rerouted: {uid} ({slot_name} -> selected_skills)"
                ));
                rerouted_skills.push(uid);
            } else {
                dest.push(uid);
            }
        }
    };

    route_non_skill_slot("selected_world_facts", orig_world_facts, &mut world_facts);
    route_non_skill_slot("selected_characters", orig_characters, &mut characters);
    route_non_skill_slot("selected_references", orig_references, &mut references);

    skills.extend(rerouted_skills);
    world_facts.extend(rerouted_world_facts);
    characters.extend(rerouted_characters);
    references.extend(rerouted_references);

    let mut seen = HashSet::<String>::new();
    skills.retain(|uid| seen.insert(uid.clone()));
    world_facts.retain(|uid| seen.insert(uid.clone()));
    characters.retain(|uid| seen.insert(uid.clone()));
    references.retain(|uid| seen.insert(uid.clone()));

    plan.selected_skills = skills;
    plan.selected_world_facts = world_facts;
    plan.selected_characters = characters;
    plan.selected_references = references;
}

#[allow(clippy::too_many_arguments)]
pub(super) fn enforce_plan_admission_invariants(
    plan: &mut ReconstructionPlan,
    candidates: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<EntryKey, Vec<String>>,
    exclusivity_index: &AuthoritativeExclusivityIndex,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    focused_sensory_books: &HashSet<String>,
    budget: usize,
    diagnostics: &mut Vec<String>,
) -> (HashSet<String>, HashSet<String>) {
    route_plan_slots_canonically(plan, candidates, diagnostics);
    promote_admissible_verbatim_spans(plan, candidates, focused_sensory_books, diagnostics);

    let mut rejected_seen: HashSet<String> = plan
        .rejected_false_positives
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    let mut global_seen_selected = HashSet::<String>::new();

    for slot in [
        &mut plan.selected_world_facts,
        &mut plan.selected_characters,
        &mut plan.selected_skills,
        &mut plan.selected_references,
    ] {
        slot.retain(|uid| {
            let Some(cand) = candidates.get(uid) else {
                return false;
            };
            if let Err((reject_reason, diag_tag)) =
                is_candidate_admissible(cand, focused_sensory_books)
            {
                if rejected_seen.insert(uid.clone()) {
                    plan.rejected_false_positives
                        .push((uid.clone(), reject_reason.to_string()));
                }
                diagnostics.push(format!("planner {diag_tag}: {uid}"));
                return false;
            }
            global_seen_selected.insert(uid.clone())
        });
    }

    // (b.0) Mandatory active entries (`forced_refs`, `@@activate`, and active `sticky`) are
    // always admitted into their canonical slot unless blocked by guarded predicate or dynamic
    // EJS guard.
    let mut auto_admitted_ids = HashSet::<String>::new();
    let mut mandatory_units: Vec<&CandidateEval> = candidates
        .values()
        .filter(|cand| {
            cand.source_mandatory_active && !global_seen_selected.contains(&cand.unit.unit_id)
        })
        .collect();
    mandatory_units.sort_by(|a, b| {
        book_scope_priority(&a.unit.book_name, book_scope_by_name)
            .cmp(&book_scope_priority(&b.unit.book_name, book_scope_by_name))
            .then_with(|| a.unit.book_name.cmp(&b.unit.book_name))
            .then_with(|| a.unit.uid.cmp(&b.unit.uid))
            .then_with(|| a.unit.byte_start.cmp(&b.unit.byte_start))
            .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
    });
    for cand in mandatory_units {
        if global_seen_selected.insert(cand.unit.unit_id.clone()) {
            push_to_canonical_slot(plan, cand);
            auto_admitted_ids.insert(cand.unit.unit_id.clone());
        }
    }

    // (b.0.5) Contract-referenced entries that pass normal admission gates (never bypassing
    // sensory-focus, global skill, or quarantine gates, and honoring explicit rejections) are
    // deterministically promoted into their canonical slot across both local and LLM paths.
    let mut contract_ref_units: Vec<&CandidateEval> = candidates
        .values()
        .filter(|cand| {
            cand.source_contract_referenced
                && !global_seen_selected.contains(&cand.unit.unit_id)
                && !rejected_seen.contains(&cand.unit.unit_id)
                && !plan.reconstructor_rejected_ids.contains(&cand.unit.unit_id)
                && is_candidate_admissible(cand, focused_sensory_books).is_ok()
        })
        .collect();
    contract_ref_units.sort_by(|a, b| {
        book_scope_priority(&a.unit.book_name, book_scope_by_name)
            .cmp(&book_scope_priority(&b.unit.book_name, book_scope_by_name))
            .then_with(|| a.unit.book_name.cmp(&b.unit.book_name))
            .then_with(|| a.unit.uid.cmp(&b.unit.uid))
            .then_with(|| a.unit.byte_start.cmp(&b.unit.byte_start))
            .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
    });
    for cand in contract_ref_units {
        if global_seen_selected.insert(cand.unit.unit_id.clone()) {
            push_to_canonical_slot(plan, cand);
            auto_admitted_ids.insert(cand.unit.unit_id.clone());
        }
    }

    // (b.1) Scope-gated `turn_contract` auto-pinning.
    let mut pinned_contracts: Vec<&CandidateEval> = candidates
        .values()
        .filter(|cand| {
            is_pinned_turn_contract(
                &cand.unit,
                cand.source_constant,
                cand.entry_total_tokens,
                book_scope_by_name,
            ) && !global_seen_selected.contains(&cand.unit.unit_id)
                && is_candidate_admissible(cand, focused_sensory_books).is_ok()
        })
        .collect();
    pinned_contracts.sort_by(|a, b| {
        book_scope_priority(&a.unit.book_name, book_scope_by_name)
            .cmp(&book_scope_priority(&b.unit.book_name, book_scope_by_name))
            .then_with(|| a.unit.book_name.cmp(&b.unit.book_name))
            .then_with(|| a.unit.uid.cmp(&b.unit.uid))
            .then_with(|| a.unit.byte_start.cmp(&b.unit.byte_start))
            .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
    });
    for cand in pinned_contracts {
        if global_seen_selected.insert(cand.unit.unit_id.clone()) {
            plan.selected_skills.push(cand.unit.unit_id.clone());
            auto_admitted_ids.insert(cand.unit.unit_id.clone());
        }
    }

    // (b.2) Same-book sensory charter co-admission.
    if let Some((matched_pos, winning_book)) =
        plan.selected_skills
            .iter()
            .enumerate()
            .find_map(|(pos, uid)| {
                let cand = candidates.get(uid)?;
                (cand.is_sensory_skill() && !cand.source_constant)
                    .then(|| (pos, cand.unit.book_name.clone()))
            })
        && let Some(charter_uid) = candidates
            .values()
            .filter(|cand| {
                cand.unit.book_name == winning_book
                    && cand.source_constant
                    && cand.is_sensory_skill()
                    && !cand.is_quarantined_ambiguous()
                    && !plan.reconstructor_rejected_ids.contains(&cand.unit.unit_id)
            })
            .map(|cand| cand.unit.uid)
            .min()
    {
        let mut charter_units: Vec<&CandidateEval> = candidates
            .values()
            .filter(|cand| {
                cand.unit.book_name == winning_book
                    && cand.unit.uid == charter_uid
                    && cand.source_constant
                    && cand.is_sensory_skill()
                    && !cand.is_quarantined_ambiguous()
                    && !plan.reconstructor_rejected_ids.contains(&cand.unit.unit_id)
            })
            .collect();
        charter_units.sort_by(|a, b| {
            a.unit
                .byte_start
                .cmp(&b.unit.byte_start)
                .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
        });

        let mut insert_idx = matched_pos + 1;
        for cand in charter_units.into_iter().take(2) {
            if global_seen_selected.insert(cand.unit.unit_id.clone()) {
                plan.selected_skills
                    .insert(insert_idx, cand.unit.unit_id.clone());
                insert_idx += 1;
                auto_admitted_ids.insert(cand.unit.unit_id.clone());
            }
        }
    }

    // (b.3) Character `core` unit co-pairing.
    let mut auto_co_paired_core_ids = HashSet::<String>::new();
    let mut char_entries_needing_core = Vec::<EntryKey>::new();
    let mut seen_char_entries = HashSet::<EntryKey>::new();
    for uid in &plan.selected_characters {
        let Some(cand) = candidates.get(uid) else {
            continue;
        };
        if cand.unit.facet != "core" {
            let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
            if seen_char_entries.insert(entry_key.clone()) {
                char_entries_needing_core.push(entry_key);
            }
        }
    }
    for entry_key in char_entries_needing_core {
        let Some(siblings) = unit_ids_by_entry.get(&entry_key) else {
            continue;
        };
        let Some(core_unit_id) = siblings.iter().find(|sib_id| {
            !rejected_seen.contains(sib_id.as_str())
                && !plan.reconstructor_rejected_ids.contains(sib_id.as_str())
                && candidates.get(*sib_id).is_some_and(|cand| {
                    cand.unit.unit_kind == UnitKind::EntityFacet
                        && cand.unit.facet == "core"
                        && is_candidate_admissible(cand, focused_sensory_books).is_ok()
                })
        }) else {
            continue;
        };
        if global_seen_selected.contains(core_unit_id) {
            continue;
        }
        if let Some(first_pos) = plan.selected_characters.iter().position(|uid| {
            candidates
                .get(uid)
                .is_some_and(|c| c.unit.book_name == entry_key.0 && c.unit.uid == entry_key.1)
        }) && global_seen_selected.insert(core_unit_id.clone())
        {
            plan.selected_characters
                .insert(first_pos, core_unit_id.clone());
            auto_admitted_ids.insert(core_unit_id.clone());
            auto_co_paired_core_ids.insert(core_unit_id.clone());
        }
    }

    if !auto_admitted_ids.is_empty() {
        plan.rejected_false_positives.retain(|(uid, _)| {
            plan.reconstructor_rejected_ids.contains(uid) || !auto_admitted_ids.contains(uid)
        });
    }

    let explicitly_selected_ids: HashSet<String> = plan
        .selected_world_facts
        .iter()
        .chain(plan.selected_characters.iter())
        .chain(plan.selected_skills.iter())
        .chain(plan.selected_references.iter())
        .cloned()
        .collect();

    // (c) Budget-proportional Atomic Rule Closure for selected gameplay_mechanics entries.
    expand_gameplay_mechanics_atomic_closure(
        &mut plan.selected_skills,
        candidates,
        unit_ids_by_entry,
        budget,
    );

    // (c.5) Enforce `Chat > Persona > Character > Global` scope priority among `turn_contract` units.
    let contract_indices: Vec<usize> = plan
        .selected_skills
        .iter()
        .enumerate()
        .filter_map(|(idx, uid)| {
            candidates
                .get(uid)
                .is_some_and(|cand| is_turn_contract_unit(&cand.unit))
                .then_some(idx)
        })
        .collect();
    if contract_indices.len() > 1 {
        let mut contract_ids: Vec<String> = contract_indices
            .iter()
            .map(|&idx| plan.selected_skills[idx].clone())
            .collect();
        contract_ids.sort_by_key(|uid| {
            candidates.get(uid).map_or(u8::MAX, |cand| {
                book_scope_priority(&cand.unit.book_name, book_scope_by_name)
            })
        });
        for (idx, uid) in contract_indices.into_iter().zip(contract_ids) {
            plan.selected_skills[idx] = uid;
        }
    }

    // (d) Post-closure atomic-group-aware cross-slot exclusivity.
    enforce_post_closure_atomic_exclusivity(
        plan,
        candidates,
        unit_ids_by_entry,
        exclusivity_index,
        diagnostics,
    );

    // (e) Strict `need_verbatim_spans` filtering against final admitted sets.
    filter_need_verbatim_to_admitted(plan, diagnostics);

    (explicitly_selected_ids, auto_co_paired_core_ids)
}

pub(super) fn enforce_post_closure_atomic_exclusivity(
    plan: &mut ReconstructionPlan,
    candidates: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<EntryKey, Vec<String>>,
    exclusivity_index: &AuthoritativeExclusivityIndex,
    diagnostics: &mut Vec<String>,
) {
    let mut entry_groups = HashMap::<EntryKey, Vec<String>>::new();
    let mut mechanics_entries = HashSet::<EntryKey>::new();

    for uid in plan
        .selected_skills
        .iter()
        .chain(plan.selected_world_facts.iter())
        .chain(plan.selected_characters.iter())
        .chain(plan.selected_references.iter())
    {
        let Some(cand) = candidates.get(uid) else {
            continue;
        };
        let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
        if is_gameplay_mechanics_unit(&cand.unit) {
            mechanics_entries.insert(entry_key.clone());
        }
        if !cand.unit.exclusive_group.is_empty() {
            let groups = entry_groups.entry(entry_key).or_default();
            if !groups.contains(&cand.unit.exclusive_group) {
                groups.push(cand.unit.exclusive_group.clone());
            }
        }
    }

    for entry_key in &mechanics_entries {
        let groups = entry_groups.entry(entry_key.clone()).or_default();
        if let Some(auth_groups) = exclusivity_index.entry_groups.get(entry_key) {
            for group in auth_groups {
                if !groups.contains(group) {
                    groups.push(group.clone());
                }
            }
        }
        if let Some(siblings) = unit_ids_by_entry.get(entry_key) {
            for sib_id in siblings {
                if let Some(cand) = candidates.get(sib_id)
                    && !cand.unit.exclusive_group.is_empty()
                    && !groups.contains(&cand.unit.exclusive_group)
                {
                    groups.push(cand.unit.exclusive_group.clone());
                }
            }
        }
    }

    let mut claimed_groups = HashMap::<String, EntryKey>::new();
    let mut mechanics_decisions = HashMap::<EntryKey, bool>::new();

    for slot in [
        &mut plan.selected_skills,
        &mut plan.selected_world_facts,
        &mut plan.selected_characters,
        &mut plan.selected_references,
    ] {
        slot.retain(|uid| {
            let Some(cand) = candidates.get(uid) else {
                return false;
            };
            let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);

            if mechanics_entries.contains(&entry_key) {
                if let Some(&admitted) = mechanics_decisions.get(&entry_key) {
                    return admitted;
                }

                let groups = entry_groups
                    .get(&entry_key)
                    .map(Vec::as_slice)
                    .unwrap_or(&[]);
                let conflict_group = groups.iter().find(|group| {
                    claimed_groups
                        .get(*group)
                        .is_some_and(|winner| exclusivity_index.conflicts(group, winner, &entry_key))
                });

                if let Some(group) = conflict_group {
                    mechanics_decisions.insert(entry_key.clone(), false);
                    diagnostics.push(format!(
                        "planner post_closure_atomic_exclusivity_dropped_entry: {}#{} (conflict on group={group})",
                        entry_key.0, entry_key.1
                    ));
                    return false;
                }

                for group in groups {
                    claimed_groups
                        .entry(group.clone())
                        .or_insert_with(|| entry_key.clone());
                }
                mechanics_decisions.insert(entry_key, true);
                return true;
            }

            if cand.unit.exclusive_group.is_empty() {
                return true;
            }

            let winner = claimed_groups
                .entry(cand.unit.exclusive_group.clone())
                .or_insert_with(|| entry_key.clone());
            if !exclusivity_index.conflicts(&cand.unit.exclusive_group, winner, &entry_key) {
                true
            } else {
                diagnostics.push(format!(
                    "planner exclusive_group_enforced: dropped conflicting unit {uid} in group {}",
                    cand.unit.exclusive_group
                ));
                false
            }
        });
    }
}

fn promote_admissible_verbatim_spans(
    plan: &mut ReconstructionPlan,
    candidates: &HashMap<String, CandidateEval>,
    focused_sensory_books: &HashSet<String>,
    diagnostics: &mut Vec<String>,
) {
    if plan.need_verbatim_spans.is_empty() {
        return;
    }

    let rejected_set: HashSet<String> = plan
        .rejected_false_positives
        .iter()
        .map(|(id, _)| id.clone())
        .chain(plan.reconstructor_rejected_ids.iter().cloned())
        .collect();

    let mut already_selected: HashSet<String> = plan
        .selected_world_facts
        .iter()
        .chain(plan.selected_characters.iter())
        .chain(plan.selected_skills.iter())
        .chain(plan.selected_references.iter())
        .cloned()
        .collect();

    let selected_admissible_entries: HashSet<EntryKey> = already_selected
        .iter()
        .filter_map(|uid| candidates.get(uid))
        .filter(|cand| is_candidate_admissible(cand, focused_sensory_books).is_ok())
        .map(|cand| (cand.unit.book_name.clone(), cand.unit.uid))
        .collect();

    let verbatim_ids: Vec<String> = plan.need_verbatim_spans.clone();
    for uid in verbatim_ids {
        if already_selected.contains(&uid) || rejected_set.contains(uid.as_str()) {
            continue;
        }
        let Some(cand) = candidates.get(&uid) else {
            continue;
        };
        if is_candidate_admissible(cand, focused_sensory_books).is_err() {
            continue;
        }

        let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
        let anchored_by_selected_entry = selected_admissible_entries.contains(&entry_key);
        let strongly_evidenced = cand.has_reason(CandidateReason::ExactKey)
            || cand.has_reason(CandidateReason::DependencyClosure)
            || cand.lexical_evidence >= 1.5;

        if !anchored_by_selected_entry && !strongly_evidenced {
            continue;
        }

        already_selected.insert(uid.clone());
        push_to_canonical_slot(plan, cand);
        diagnostics.push(format!("planner verbatim_span_safely_promoted: {uid}"));
    }
}

fn filter_need_verbatim_to_admitted(plan: &mut ReconstructionPlan, diagnostics: &mut Vec<String>) {
    let admitted: HashSet<&str> = plan
        .selected_world_facts
        .iter()
        .chain(plan.selected_characters.iter())
        .chain(plan.selected_skills.iter())
        .chain(plan.selected_references.iter())
        .map(String::as_str)
        .collect();
    let rejected: HashSet<&str> = plan
        .rejected_false_positives
        .iter()
        .map(|(id, _)| id.as_str())
        .chain(plan.reconstructor_rejected_ids.iter().map(String::as_str))
        .collect();

    plan.need_verbatim_spans.retain(|uid| {
        if admitted.contains(uid.as_str()) && !rejected.contains(uid.as_str()) {
            true
        } else {
            diagnostics.push(format!("planner verbatim_span_unadmitted_rejected: {uid}"));
            false
        }
    });
}

/// Structural token allowance for short-card atomic mechanics grouping (NOT a content truncation
/// ceiling and distinct from infrastructure OOM guards like `MAX_DYNAMIC_EJS_RUNTIME_BYTES`).
fn compact_mechanics_token_allowance(budget: usize) -> usize {
    (budget / 2).max(COMPACT_ATOMIC_MECHANICS_MAX_TOKENS)
}

/// Short-card atomic structural threshold: never truncates any content; only determines whether
/// a compact mechanics entry merges all sibling chapters into ONE whole-entry atomic group vs
/// per-module atomic groups (`mechanics_mod:*`).
fn is_compact_atomic_mechanics_entry(
    entry_key: &EntryKey,
    candidates: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<EntryKey, Vec<String>>,
    budget: usize,
) -> bool {
    let Some(siblings) = unit_ids_by_entry.get(entry_key) else {
        return true;
    };
    let mut count = 0usize;
    let mut total_tokens = 0usize;
    let mut distinct_modules = HashSet::<String>::new();
    for sib_id in siblings {
        if let Some(cand) = candidates.get(sib_id)
            && is_gameplay_mechanics_unit(&cand.unit)
        {
            count += 1;
            total_tokens = total_tokens.saturating_add(cand.unit.token_count);
            distinct_modules.insert(module_scope_key(&cand.unit));
        }
    }
    (distinct_modules.len() <= 1 && total_tokens <= compact_mechanics_token_allowance(budget))
        || (count <= COMPACT_ATOMIC_MECHANICS_MAX_UNITS
            && total_tokens <= COMPACT_ATOMIC_MECHANICS_MAX_TOKENS)
}

fn first_mechanics_unit_id_for_entry<'a>(
    entry_key: &EntryKey,
    candidates: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &'a HashMap<EntryKey, Vec<String>>,
) -> Option<&'a str> {
    unit_ids_by_entry.get(entry_key)?.iter().find_map(|sib_id| {
        candidates
            .get(sib_id)
            .filter(|c| is_gameplay_mechanics_unit(&c.unit))
            .map(|_| sib_id.as_str())
    })
}

fn is_digits_or_fraction(s: &str) -> bool {
    let t = s.trim();
    if t.is_empty() {
        return false;
    }
    if let Some((a, b)) = t.split_once('/') {
        let a = a.trim();
        let b = b.trim();
        !a.is_empty()
            && !b.is_empty()
            && a.chars().all(|c| c.is_ascii_digit())
            && b.chars().all(|c| c.is_ascii_digit())
    } else {
        t.chars().all(|c| c.is_ascii_digit())
    }
}

fn is_subdivision_token(inner: &str) -> bool {
    let trimmed = inner.trim();
    if trimmed.is_empty() {
        return false;
    }
    if is_digits_or_fraction(trimmed) {
        return true;
    }
    let lower = trimmed.to_lowercase();
    if let Some(rest) = lower.strip_prefix("part") {
        let rest = rest
            .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '.' | ':' | '-' | '#'));
        return is_digits_or_fraction(rest);
    }
    if let Some(rest) = lower.strip_prefix('p')
        && !rest.is_empty()
        && is_digits_or_fraction(rest)
    {
        return true;
    }
    if let Some(rest) = trimmed.strip_prefix('第')
        && let Some(num) = rest
            .strip_suffix("部分")
            .or_else(|| rest.strip_suffix('段'))
            .or_else(|| rest.strip_suffix('节'))
    {
        return is_digits_or_fraction(num);
    }
    false
}

fn split_trailing_parens(s: &str) -> Option<(&str, &str)> {
    let (open, close) = if s.ends_with(')') {
        ('(', ')')
    } else if s.ends_with('）') {
        ('（', '）')
    } else {
        return None;
    };
    let without_close = s.strip_suffix(close)?;
    let open_pos = without_close.rfind(open)?;
    let head = &without_close[..open_pos];
    let inner = &without_close[open_pos + open.len_utf8()..];
    Some((head, inner))
}

fn trim_trailing_heading_sep(s: &str) -> &str {
    s.trim_end_matches(|c: char| {
        c.is_whitespace() || matches!(c, '-' | '–' | '—' | '·' | ':' | '：' | '/')
    })
}

fn strip_trailing_part_clause(s: &str) -> Option<&str> {
    let lower = s.to_lowercase();
    if let Some(part_pos) = lower.rfind("part") {
        let tail = s[part_pos + 4..]
            .trim_start_matches(|c: char| c.is_whitespace() || matches!(c, '.' | ':' | '-' | '#'));
        if is_digits_or_fraction(tail) {
            let prefix = &s[..part_pos];
            let preceded_by_boundary = prefix.chars().next_back().is_some_and(|c| {
                c.is_whitespace() || matches!(c, '-' | '–' | '—' | '·' | ':' | '：' | '/')
            });
            if preceded_by_boundary {
                let head = trim_trailing_heading_sep(prefix);
                if !head.is_empty() {
                    return Some(head);
                }
            }
        }
    }
    if let Some(stripped) = s
        .strip_suffix("部分")
        .and_then(|before_suffix| before_suffix.rfind('第').map(|pos| (pos, before_suffix)))
    {
        let (di_pos, before_suffix) = stripped;
        let num = &before_suffix[di_pos + '第'.len_utf8()..];
        if is_digits_or_fraction(num) {
            let head = trim_trailing_heading_sep(&s[..di_pos]);
            if !head.is_empty() {
                return Some(head);
            }
        }
    }
    None
}

fn module_scope_key(unit: &CompiledUnit) -> String {
    let mut s = unit.title.trim();
    loop {
        let before = s;
        if let Some((head, inner)) = split_trailing_parens(s)
            && is_subdivision_token(inner)
        {
            let trimmed = trim_trailing_heading_sep(head);
            if !trimmed.is_empty() {
                s = trimmed;
                if s != before {
                    continue;
                }
            }
        }
        if let Some(hash_pos) = s.rfind('#') {
            let tail = s[hash_pos + 1..].trim();
            if is_digits_or_fraction(tail) {
                let head = trim_trailing_heading_sep(&s[..hash_pos]);
                if !head.is_empty() {
                    s = head;
                    continue;
                }
            }
        }
        if let Some(head) = strip_trailing_part_clause(s) {
            s = head;
            continue;
        }
        break;
    }

    let normalized = collapse_whitespace(s).to_lowercase();
    if normalized.is_empty() {
        unit.unit_id.clone()
    } else {
        normalized
    }
}

fn expand_gameplay_mechanics_atomic_closure(
    selected_skills: &mut Vec<String>,
    candidates: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<EntryKey, Vec<String>>,
    budget: usize,
) {
    let mut selected_ids_by_entry = HashMap::<EntryKey, HashSet<String>>::new();
    for uid in selected_skills.iter() {
        if let Some(cand) = candidates.get(uid)
            && is_gameplay_mechanics_unit(&cand.unit)
        {
            selected_ids_by_entry
                .entry((cand.unit.book_name.clone(), cand.unit.uid))
                .or_default()
                .insert(uid.clone());
        }
    }

    let closure_token_budget = compact_mechanics_token_allowance(budget);
    let speculative_extra_token_budget = budget
        .saturating_div(4)
        .clamp(600, 3200)
        .min(closure_token_budget);
    let mut expanded = Vec::<String>::with_capacity(selected_skills.len());
    let mut seen_units = HashSet::<String>::new();
    let mut expanded_entries = HashSet::<EntryKey>::new();

    for uid in selected_skills.iter() {
        let Some(cand) = candidates.get(uid) else {
            continue;
        };
        if is_gameplay_mechanics_unit(&cand.unit) {
            let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
            if expanded_entries.insert(entry_key.clone()) {
                if let Some(siblings) = unit_ids_by_entry.get(&entry_key) {
                    let mechanics_siblings: Vec<&String> = siblings
                        .iter()
                        .filter(|sib_id| {
                            candidates
                                .get(*sib_id)
                                .is_some_and(|c| is_gameplay_mechanics_unit(&c.unit))
                        })
                        .collect();

                    let is_compact = is_compact_atomic_mechanics_entry(
                        &entry_key,
                        candidates,
                        unit_ids_by_entry,
                        budget,
                    );

                    let chosen_indices: Vec<usize> = if is_compact {
                        // Single-module or compact atomic mechanics card: admit every sibling
                        // unit without rigid 6-unit caps.
                        (0..mechanics_siblings.len()).collect()
                    } else {
                        // Multi-chapter / multi-module rulebook (module-level atomic closure):
                        // 1. Always admit the core module (module 0) and EVERY explicitly selected
                        //    module IN FULL with zero 6-unit truncation.
                        // 2. Speculatively attach at most 1 strongly query-matched unselected
                        //    module atomically only when the combined footprint stays compact
                        //    (`<= speculative_extra_token_budget`), never pulling unrelated or
                        //    oversized unselected chapters.
                        let mut modules = Vec::<(String, Vec<usize>)>::new();
                        let mut module_index_by_key = HashMap::<String, usize>::new();
                        for (idx, sib_id) in mechanics_siblings.iter().enumerate() {
                            let key = candidates
                                .get(*sib_id)
                                .map(|c| module_scope_key(&c.unit))
                                .unwrap_or_else(|| (*sib_id).clone());
                            let mod_idx =
                                *module_index_by_key.entry(key.clone()).or_insert_with(|| {
                                    let next = modules.len();
                                    modules.push((key, Vec::new()));
                                    next
                                });
                            modules[mod_idx].1.push(idx);
                        }

                        let selected_set = selected_ids_by_entry.get(&entry_key);
                        let mut admitted_modules = HashSet::<usize>::new();
                        if !modules.is_empty() {
                            admitted_modules.insert(0);
                        }
                        for (mod_idx, (_, unit_indices)) in modules.iter().enumerate() {
                            if unit_indices.iter().any(|&idx| {
                                selected_set.is_some_and(|s| s.contains(mechanics_siblings[idx]))
                            }) {
                                admitted_modules.insert(mod_idx);
                            }
                        }

                        let mut chosen = Vec::<usize>::new();
                        let mut chosen_tokens = 0usize;
                        for (mod_idx, (_, unit_indices)) in modules.iter().enumerate() {
                            if admitted_modules.contains(&mod_idx) {
                                for &idx in unit_indices {
                                    chosen.push(idx);
                                    if let Some(c) = candidates.get(mechanics_siblings[idx]) {
                                        chosen_tokens =
                                            chosen_tokens.saturating_add(c.unit.token_count);
                                    }
                                }
                            }
                        }

                        if chosen_tokens < speculative_extra_token_budget {
                            let mut extra_modules = Vec::<(f32, usize, usize, usize)>::new();
                            for (mod_idx, (_, unit_indices)) in modules.iter().enumerate() {
                                if admitted_modules.contains(&mod_idx) {
                                    continue;
                                }
                                let mut has_strong_lexical = false;
                                let mut max_score = f32::NEG_INFINITY;
                                let mut mod_tokens = 0usize;
                                for &idx in unit_indices {
                                    if let Some(c) = candidates.get(mechanics_siblings[idx]) {
                                        if c.lexical_evidence >= 1.2 {
                                            has_strong_lexical = true;
                                        }
                                        max_score = max_score.max(c.score);
                                        mod_tokens = mod_tokens.saturating_add(c.unit.token_count);
                                    }
                                }
                                if has_strong_lexical {
                                    let earliest_idx =
                                        unit_indices.first().copied().unwrap_or(usize::MAX);
                                    extra_modules.push((
                                        max_score,
                                        earliest_idx,
                                        mod_idx,
                                        mod_tokens,
                                    ));
                                }
                            }
                            extra_modules.sort_by(|a, b| {
                                b.0.total_cmp(&a.0)
                                    .then_with(|| a.1.cmp(&b.1))
                                    .then_with(|| a.2.cmp(&b.2))
                            });
                            for (_, _, mod_idx, mod_tokens) in extra_modules {
                                if chosen_tokens.saturating_add(mod_tokens)
                                    <= speculative_extra_token_budget
                                {
                                    chosen.extend(modules[mod_idx].1.iter().copied());
                                    break;
                                }
                            }
                        }

                        chosen.sort_unstable();
                        chosen
                    };

                    for idx in chosen_indices {
                        let sib_id = mechanics_siblings[idx];
                        if seen_units.insert(sib_id.clone()) {
                            expanded.push(sib_id.clone());
                        }
                    }
                } else if seen_units.insert(uid.clone()) {
                    expanded.push(uid.clone());
                }
            }
        } else if seen_units.insert(uid.clone()) {
            expanded.push(uid.clone());
        }
    }

    *selected_skills = expanded;
}

pub(super) fn is_compressed_unit(unit: &CompiledUnit) -> bool {
    unit.token_count > estimate_tokens_fast(&unit.compact_text) + VERBATIM_COMPRESSION_GAP_TOKENS
}

pub(super) fn is_compressed_mechanics_unit(unit: &CompiledUnit) -> bool {
    unit.token_count
        > estimate_tokens_fast(&unit.compact_text) + MECHANICS_VERBATIM_COMPRESSION_GAP_TOKENS
}

fn unit_flagged_dynamic_ejs(unit: &CompiledUnit) -> bool {
    unit.requires_runtime_eval || unit.compact_text.contains(DYNAMIC_EJS_RUNTIME_MARKER)
}

fn collect_flagged_dynamic_entries(
    plan: &ReconstructionPlan,
    candidates_by_id: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<EntryKey, Vec<String>>,
) -> HashSet<EntryKey> {
    let mut dynamic_entries = HashSet::<EntryKey>::new();
    let mut checked_entries = HashSet::<EntryKey>::new();

    for unit_id in plan
        .selected_world_facts
        .iter()
        .chain(plan.selected_characters.iter())
        .chain(plan.selected_skills.iter())
        .chain(plan.selected_references.iter())
        .chain(plan.need_verbatim_spans.iter())
    {
        let Some(cand) = candidates_by_id.get(unit_id) else {
            continue;
        };
        let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
        if cand.entry.requires_runtime_eval || unit_flagged_dynamic_ejs(&cand.unit) {
            dynamic_entries.insert(entry_key.clone());
        }
        if checked_entries.insert(entry_key.clone())
            && let Some(siblings) = unit_ids_by_entry.get(&entry_key)
        {
            for sib_id in siblings {
                if let Some(sib) = candidates_by_id.get(sib_id)
                    && (sib.entry.requires_runtime_eval || unit_flagged_dynamic_ejs(&sib.unit))
                {
                    dynamic_entries.insert(entry_key.clone());
                    break;
                }
            }
        }
    }

    dynamic_entries
}

pub(super) fn is_valid_live_entry(entry: &WorldEntry, expected_sha: &str) -> bool {
    let live_sha = effective_entry_sha256(entry);
    let raw_sha = sha256_hex(&entry.content);
    let (live_role, live_audience, live_guarded) = detect_entry_role_and_audience(entry);
    live_sha == expected_sha
        && raw_sha == expected_sha
        && live_audience == EntryAudience::Foreground
        && live_role != EntrySemanticRole::AssetComponent
        && live_guarded.is_none()
}

/// Prepared Step 3 state fetched ONCE outside the deterministic replay convergence loop so
/// checkpointed retries perform zero additional SQLite/storage IO.
pub(super) struct Step3PreparedState {
    pub(super) raw_entry_by_key: HashMap<EntryKey, WorldEntry>,
    pub(super) dynamic_eval_unit_keys: HashMap<String, EntryKey>,
    pub(super) pre_evaluated_unit_texts: HashMap<String, String>,
    pub(super) verbatim_texts: HashMap<String, String>,
    pub(super) overflow_degraded_compact_ids: HashSet<String>,
    pub(super) forced_pointer_ids: HashSet<String>,
}

enum DynamicEvalRejection {
    Empty,
    OversizedBytes(usize),
    ExceedsTurnBudget(usize),
}

fn validate_dynamic_eval_text(trimmed: &str, budget: usize) -> Result<(), DynamicEvalRejection> {
    if trimmed.is_empty() {
        return Err(DynamicEvalRejection::Empty);
    }
    if trimmed.len() > MAX_DYNAMIC_EJS_RUNTIME_BYTES {
        return Err(DynamicEvalRejection::OversizedBytes(trimmed.len()));
    }
    let est_tokens = estimate_tokens_fast(trimmed);
    if est_tokens > budget {
        return Err(DynamicEvalRejection::ExceedsTurnBudget(est_tokens));
    }
    Ok(())
}

fn format_dynamic_eval_rejection_diagnostic(
    unit_id: &str,
    budget: usize,
    reason: DynamicEvalRejection,
) -> String {
    match reason {
        DynamicEvalRejection::Empty => {
            format!("planner dynamic_ejs_evaluated_empty: {unit_id}")
        }
        DynamicEvalRejection::OversizedBytes(bytes) => {
            format!(
                "planner dynamic_ejs_oversized_bytes_rejected: {unit_id} (bytes={bytes} > max={MAX_DYNAMIC_EJS_RUNTIME_BYTES})"
            )
        }
        DynamicEvalRejection::ExceedsTurnBudget(est_tokens) => {
            format!(
                "planner dynamic_ejs_exceeds_turn_budget_rejected: {unit_id} (est_tokens={est_tokens} > budget={budget})"
            )
        }
    }
}

/// Step 3A: Batch-fetches raw `WorldEntry`s ONCE via `get_entries_by_keys`, enforces whole-entry
/// dynamic EJS protection (blocking all sibling chunks when unevaluable, collapsing to a single
/// representative unit per entry when evaluable), and performs budget-driven full-first LoD-0
/// verbatim hydration strictly for non-dynamic entries with zero mid-pipeline token truncation.
#[allow(clippy::too_many_arguments)]
pub(super) async fn prepare_step3_closure_state(
    service: &WorldCompilerService,
    req: &PlannedWorldContextRequest,
    plan: &mut ReconstructionPlan,
    candidates_by_id: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<EntryKey, Vec<String>>,
    exclusivity_index: &AuthoritativeExclusivityIndex,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    explicitly_selected_ids: &HashSet<String>,
    auto_co_paired_core_ids: &HashSet<String>,
    query_signals: &QuerySignals,
    focused_sensory_books: &HashSet<String>,
    budget: usize,
    runtime_evaluator: Option<&dyn WorldEntryRuntimeEvaluator>,
    trace: &mut WorldCompilerTurnTrace,
) -> Result<Step3PreparedState, ApplicationError> {
    let can_eval_dynamic_ejs = runtime_evaluator.is_some_and(|e| e.supports_dynamic_ejs());
    let mut dynamic_entry_keys =
        collect_flagged_dynamic_entries(plan, candidates_by_id, unit_ids_by_entry);

    // 1. Budget-Driven Full-First Hydration for non-dynamic units (when atomic closure is enabled).
    //    Priority tiers:
    //      1) Explicit Reconstructor `need_verbatim_spans`
    //      2) All compressed `turn_contract` & `gameplay_mechanics` units
    //      3) Detail-question targeted units (plus matching compressed sibling units)
    //      4) All remaining compressed admitted characters, world facts, sensory/other skills,
    //         and reference notes
    //    Accumulates up to `budget * 2` raw tokens (no rigid 6-span cap); `brief.rs` handles
    //    progressive LoD-0 -> LoD-1 -> LoD-2 fallback under the real hard token budget.
    let mut verbatim_targets = Vec::<String>::new();
    let mut promoted_sibling_ids = Vec::<String>::new();

    if req.enable_atomic_closure {
        let rejected_verbatim_ids: HashSet<&str> = plan
            .reconstructor_rejected_ids
            .iter()
            .map(String::as_str)
            .chain(
                plan.rejected_false_positives
                    .iter()
                    .map(|(id, _)| id.as_str()),
            )
            .collect();

        // `(tier_rank, within_tier_order, unit_id, is_promoted_sibling)`
        // Priority order selects highest-value spans first under `raw_hydration_allowance`;
        // accepted spans then sort by `(tier_rank, within_tier_order)` so Tier 2 rule spans
        // preserve ascending document / `selected_skills` order in `verbatim_spans_fetched`.
        let mut prioritized_candidates = Vec::<(u8, usize, String, bool)>::new();
        let mut queued_ids = HashSet::<String>::new();

        // Tier 1: Explicit Reconstructor `need_verbatim_spans`.
        for (idx, unit_id) in std::mem::take(&mut plan.need_verbatim_spans)
            .into_iter()
            .enumerate()
        {
            if rejected_verbatim_ids.contains(unit_id.as_str()) {
                continue;
            }
            if let Some(cand) = candidates_by_id.get(&unit_id)
                && !dynamic_entry_keys.contains(&(cand.unit.book_name.clone(), cand.unit.uid))
                && queued_ids.insert(unit_id.clone())
            {
                prioritized_candidates.push((0, idx, unit_id, false));
            }
        }

        // Tier 2: All compressed admitted `turn_contract` & `gameplay_mechanics` units.
        let mut rule_verbatim_candidates =
            Vec::<(bool, bool, bool, f32, usize, usize, String)>::new();
        for (orig_idx, unit_id) in plan.selected_skills.iter().enumerate() {
            if rejected_verbatim_ids.contains(unit_id.as_str())
                || queued_ids.contains(unit_id.as_str())
            {
                continue;
            }
            if let Some(cand) = candidates_by_id.get(unit_id) {
                let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
                if !dynamic_entry_keys.contains(&entry_key)
                    && (is_turn_contract_unit(&cand.unit) || is_gameplay_mechanics_unit(&cand.unit))
                    && is_compressed_mechanics_unit(&cand.unit)
                {
                    let is_pinned_contract = is_pinned_turn_contract(
                        &cand.unit,
                        cand.source_constant,
                        cand.entry_total_tokens,
                        book_scope_by_name,
                    );
                    let is_first = if is_turn_contract_unit(&cand.unit) {
                        unit_ids_by_entry
                            .get(&entry_key)
                            .and_then(|ids| {
                                ids.iter().find(|id| {
                                    candidates_by_id
                                        .get(*id)
                                        .is_some_and(|c| is_turn_contract_unit(&c.unit))
                                })
                            })
                            .map(String::as_str)
                            == Some(unit_id.as_str())
                    } else {
                        first_mechanics_unit_id_for_entry(
                            &entry_key,
                            candidates_by_id,
                            unit_ids_by_entry,
                        ) == Some(unit_id.as_str())
                    };
                    let is_explicit = explicitly_selected_ids.contains(unit_id);
                    rule_verbatim_candidates.push((
                        is_pinned_contract,
                        is_first,
                        is_explicit,
                        cand.score,
                        cand.unit.byte_start,
                        orig_idx,
                        unit_id.clone(),
                    ));
                }
            }
        }
        rule_verbatim_candidates.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| b.3.total_cmp(&a.3))
                .then_with(|| a.4.cmp(&b.4))
                .then_with(|| a.5.cmp(&b.5))
        });
        for (_, _, _, _, _, orig_idx, unit_id) in rule_verbatim_candidates {
            if queued_ids.insert(unit_id.clone()) {
                prioritized_candidates.push((1, orig_idx, unit_id, false));
            }
        }

        // Tier 3: Detail-question targeted selected units & matching compressed siblings.
        if is_verbatim_detail_question(&query_signals.user_lower) {
            let already_queued_list: Vec<String> = prioritized_candidates
                .iter()
                .map(|(_, _, id, _)| id.clone())
                .collect();
            let (selected_picks, sibling_picks) = pick_deterministic_verbatim_targets(
                plan,
                candidates_by_id,
                unit_ids_by_entry,
                exclusivity_index,
                &dynamic_entry_keys,
                query_signals,
                &already_queued_list,
                auto_co_paired_core_ids,
                &rejected_verbatim_ids,
                focused_sensory_books,
            );
            let mut tier3_order = 0usize;
            for pick in selected_picks {
                if !rejected_verbatim_ids.contains(pick.as_str()) && queued_ids.insert(pick.clone())
                {
                    prioritized_candidates.push((2, tier3_order, pick, false));
                    tier3_order += 1;
                }
            }
            for pick in sibling_picks {
                if !rejected_verbatim_ids.contains(pick.as_str()) && queued_ids.insert(pick.clone())
                {
                    prioritized_candidates.push((2, tier3_order, pick, true));
                    tier3_order += 1;
                }
            }
        }

        // Tier 4: All remaining compressed admitted characters, world facts, skills (including
        // focused sensory craft), and reference notes with actual turn relevance (or mandatory /
        // contract-referenced status) so large budgets render LoD-0 verbatim without inflating
        // irrelevant constant background entries.
        let mut remaining_compressed = Vec::<(bool, u8, f32, usize, String)>::new();
        let slot_priorities: [(u8, &[String]); 4] = [
            (3, &plan.selected_characters),
            (2, &plan.selected_world_facts),
            (1, &plan.selected_skills),
            (0, &plan.selected_references),
        ];
        for (slot_rank, slot_ids) in slot_priorities {
            for unit_id in slot_ids {
                if rejected_verbatim_ids.contains(unit_id.as_str())
                    || queued_ids.contains(unit_id.as_str())
                {
                    continue;
                }
                let Some(cand) = candidates_by_id.get(unit_id) else {
                    continue;
                };
                let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
                let is_irrelevant_constant_background = cand.source_constant
                    && !has_turn_relevance_evidence(cand)
                    && !is_turn_contract_unit(&cand.unit)
                    && !cand.source_mandatory_active
                    && !cand.source_contract_referenced;
                let is_closure_compressed = cand.has_reason(CandidateReason::DependencyClosure)
                    && cand.unit.token_count > estimate_tokens_fast(&cand.unit.compact_text);
                if dynamic_entry_keys.contains(&entry_key)
                    || unit_flagged_dynamic_ejs(&cand.unit)
                    || (!is_compressed_unit(&cand.unit) && !is_closure_compressed)
                    || is_irrelevant_constant_background
                {
                    continue;
                }
                let priority_linked = cand.source_mandatory_active
                    || cand.source_contract_referenced
                    || cand.has_reason(CandidateReason::DependencyClosure);
                remaining_compressed.push((
                    priority_linked,
                    slot_rank,
                    cand.score,
                    cand.unit.byte_start,
                    unit_id.clone(),
                ));
            }
        }
        remaining_compressed.sort_by(|a, b| {
            b.0.cmp(&a.0)
                .then_with(|| b.1.cmp(&a.1))
                .then_with(|| b.2.total_cmp(&a.2))
                .then_with(|| a.3.cmp(&b.3))
                .then_with(|| a.4.cmp(&b.4))
        });
        for (tier4_order, (_, _, _, _, unit_id)) in remaining_compressed.into_iter().enumerate() {
            if queued_ids.insert(unit_id.clone()) {
                prioritized_candidates.push((3, tier4_order, unit_id, false));
            }
        }

        // Budget-driven accumulation up to `budget * 2` raw tokens.
        // Skip any static unit whose own raw estimate already exceeds the entire turn `budget`,
        // avoiding pointless storage fetches and large-string copies for LoD-0 spans that can
        // never fit (they fall straight back to existing LoD-1 `compact_text`).
        let raw_hydration_allowance = budget.saturating_mul(2);
        let mut accumulated_raw_tokens = 0usize;
        let mut accepted_candidates = Vec::<(u8, usize, String, bool)>::new();
        for (tier_rank, within_tier_order, unit_id, is_promoted_sibling) in prioritized_candidates {
            let Some(cand) = candidates_by_id.get(&unit_id) else {
                continue;
            };
            if cand.unit.token_count > budget {
                continue;
            }
            let unit_tokens = cand.unit.token_count.max(1);
            let fits_allowance = accumulated_raw_tokens.saturating_add(unit_tokens)
                <= raw_hydration_allowance
                || (accepted_candidates.is_empty() && unit_tokens <= budget);
            if !fits_allowance {
                continue;
            }
            accumulated_raw_tokens = accumulated_raw_tokens.saturating_add(unit_tokens);
            accepted_candidates.push((tier_rank, within_tier_order, unit_id, is_promoted_sibling));
        }
        accepted_candidates
            .sort_by_key(|&(tier_rank, within_tier_order, _, _)| (tier_rank, within_tier_order));
        for (_, _, unit_id, is_promoted_sibling) in accepted_candidates {
            verbatim_targets.push(unit_id.clone());
            if is_promoted_sibling {
                promoted_sibling_ids.push(unit_id);
            }
        }
    }

    // 2. Collect bounded raw-entry fetch keys ONCE outside the replay convergence loop.
    let mut fetch_keys = Vec::<EntryKey>::new();
    let mut seen_fetch_keys = HashSet::<EntryKey>::new();
    let mut push_fetch_key = |key: EntryKey| {
        if seen_fetch_keys.insert(key.clone()) {
            fetch_keys.push(key);
        }
    };

    for unit_id in &verbatim_targets {
        if let Some(eval) = candidates_by_id.get(unit_id) {
            push_fetch_key((eval.unit.book_name.clone(), eval.unit.uid));
        }
    }
    for unit_id in plan
        .selected_world_facts
        .iter()
        .chain(plan.selected_characters.iter())
        .chain(plan.selected_skills.iter())
        .chain(plan.selected_references.iter())
    {
        if let Some(eval) = candidates_by_id.get(unit_id) {
            let key = (eval.unit.book_name.clone(), eval.unit.uid);
            if dynamic_entry_keys.contains(&key)
                && can_eval_dynamic_ejs
                && !req.pre_evaluated_entries.contains_key(&key)
            {
                push_fetch_key(key);
            }
        }
    }

    let raw_entry_by_key: HashMap<EntryKey, WorldEntry> = if fetch_keys.is_empty() {
        HashMap::new()
    } else {
        service
            .world_info_repository()
            .get_entries_by_keys(&fetch_keys)
            .await?
            .into_iter()
            .map(|e| ((e.book_name.clone(), e.uid), e))
            .collect()
    };

    // Upgrade any fetched raw entry whose full content contains dynamic EJS into whole-entry
    // dynamic EJS protection so legacy unflagged caches can never leak raw or sibling chunks.
    for (key, raw_entry) in &raw_entry_by_key {
        if has_dynamic_ejs_logic(&raw_entry.content) {
            dynamic_entry_keys.insert(key.clone());
        }
    }

    // 3. Whole-entry dynamic EJS admission gating & representative-unit collapsing.
    //    No `runtime_evaluator.evaluate_entry` side effects happen here; live evaluation is
    //    deferred into the checkpointed replay loop (`converge_and_render_scene_brief`).
    let mut dynamic_eval_unit_keys = HashMap::<String, EntryKey>::new();
    let mut pre_evaluated_unit_texts = HashMap::<String, String>::new();
    let mut claimed_dynamic_entries = HashSet::<EntryKey>::new();
    let mut dropped_dynamic_ids = HashSet::<String>::new();
    let mut blocked_dynamic_entries = HashSet::<EntryKey>::new();
    let mut failed_dynamic_entries = HashSet::<EntryKey>::new();

    let admitted_snapshot: Vec<String> = plan
        .selected_world_facts
        .iter()
        .chain(plan.selected_characters.iter())
        .chain(plan.selected_skills.iter())
        .chain(plan.selected_references.iter())
        .cloned()
        .collect();

    for unit_id in admitted_snapshot {
        let Some(cand) = candidates_by_id.get(&unit_id) else {
            continue;
        };
        let key = (cand.unit.book_name.clone(), cand.unit.uid);
        if !dynamic_entry_keys.contains(&key) {
            continue;
        }

        if let Some(pre_eval) = req.pre_evaluated_entries.get(&key) {
            let trimmed = pre_eval.trim();
            if let Err(reason) = validate_dynamic_eval_text(trimmed, budget) {
                dropped_dynamic_ids.insert(unit_id.clone());
                if failed_dynamic_entries.insert(key) {
                    trace
                        .diagnostics
                        .push(format_dynamic_eval_rejection_diagnostic(
                            &unit_id, budget, reason,
                        ));
                }
            } else if claimed_dynamic_entries.insert(key) {
                pre_evaluated_unit_texts.insert(unit_id, trimmed.to_string());
            } else {
                // Strictly drop all sibling units so a dynamic entry emits at most once.
                dropped_dynamic_ids.insert(unit_id);
            }
            continue;
        }

        if can_eval_dynamic_ejs {
            if failed_dynamic_entries.contains(&key) {
                dropped_dynamic_ids.insert(unit_id);
                continue;
            }
            if !claimed_dynamic_entries.insert(key.clone()) {
                dropped_dynamic_ids.insert(unit_id);
                continue;
            }

            let is_live_valid = match raw_entry_by_key.get(&key) {
                Some(raw_entry) => {
                    if !is_valid_live_entry(raw_entry, &cand.unit.content_sha256) {
                        trace.diagnostics.push(format!(
                            "planner dynamic_ejs_hash_mismatch_rejected: {unit_id}"
                        ));
                        false
                    } else {
                        true
                    }
                }
                None => {
                    trace.diagnostics.push(format!(
                        "planner dynamic_ejs_missing_raw_entry: {}#{}",
                        key.0, key.1
                    ));
                    false
                }
            };

            if is_live_valid {
                dynamic_eval_unit_keys.insert(unit_id, key);
            } else {
                claimed_dynamic_entries.remove(&key);
                failed_dynamic_entries.insert(key);
                dropped_dynamic_ids.insert(unit_id.clone());
                trace
                    .diagnostics
                    .push(format!("planner dynamic_ejs_evaluated_empty: {unit_id}"));
            }
            continue;
        }

        // Dynamic EJS evaluation unavailable (no evaluator or `supports_dynamic_ejs() == false`)
        // AND not in `pre_evaluated_entries`: strictly drop EVERY unit of this entry and record
        // `blocked_guarded_predicates` so zero sibling branches ever leak.
        dropped_dynamic_ids.insert(unit_id);
        if blocked_dynamic_entries.insert(key.clone()) {
            trace.blocked_guarded_predicates.push(format!(
                "{}#{}: unevaluated_dynamic_ejs_requires_runtime",
                key.0, key.1
            ));
        }
    }

    if !dropped_dynamic_ids.is_empty() {
        remove_units_from_plan(plan, &dropped_dynamic_ids);
    }

    // 4. 1-Hop RLM Verbatim Span Extraction strictly for non-dynamic targets.
    let mut verbatim_texts = HashMap::<String, String>::new();
    if req.enable_atomic_closure {
        for unit_id in verbatim_targets {
            if dropped_dynamic_ids.contains(&unit_id)
                || dynamic_eval_unit_keys.contains_key(&unit_id)
                || pre_evaluated_unit_texts.contains_key(&unit_id)
            {
                continue;
            }
            let Some(eval) = candidates_by_id.get(&unit_id) else {
                continue;
            };
            let key = (eval.unit.book_name.clone(), eval.unit.uid);
            if dynamic_entry_keys.contains(&key) {
                continue;
            }
            if let Some(entry) = raw_entry_by_key.get(&key) {
                if has_dynamic_ejs_logic(&entry.content) {
                    continue;
                }
                if !is_valid_live_entry(entry, &eval.unit.content_sha256) {
                    trace.diagnostics.push(format!(
                        "planner verbatim_hash_mismatch_rejected: {}",
                        eval.unit.unit_id
                    ));
                } else if let Some(slice) = eval.unit.source_span().extract_slice(&entry.content) {
                    if has_dynamic_ejs_logic(slice) {
                        continue;
                    }
                    let trimmed = slice.trim();
                    if !trimmed.is_empty() {
                        if trimmed.len() > MAX_DYNAMIC_EJS_RUNTIME_BYTES
                            || estimate_tokens_fast(trimmed) > budget
                        {
                            continue;
                        }
                        verbatim_texts.insert(unit_id.clone(), trimmed.to_string());
                        trace.verbatim_spans_fetched.push(unit_id);
                    }
                }
            }
        }

        let mut already_selected: HashSet<String> = plan
            .selected_world_facts
            .iter()
            .chain(plan.selected_characters.iter())
            .chain(plan.selected_skills.iter())
            .chain(plan.selected_references.iter())
            .cloned()
            .collect();
        let mut promoted_any_sibling = false;
        for sib_id in promoted_sibling_ids {
            if !verbatim_texts.contains_key(&sib_id) || !already_selected.insert(sib_id.clone()) {
                continue;
            }
            if let Some(cand) = candidates_by_id.get(&sib_id) {
                let key = (cand.unit.book_name.clone(), cand.unit.uid);
                if dynamic_entry_keys.contains(&key) {
                    continue;
                }
                push_to_canonical_slot(plan, cand);
                promoted_any_sibling = true;
            }
        }

        if promoted_any_sibling {
            enforce_post_closure_atomic_exclusivity(
                plan,
                candidates_by_id,
                unit_ids_by_entry,
                exclusivity_index,
                &mut trace.diagnostics,
            );
            let final_admitted: HashSet<&str> = plan
                .selected_world_facts
                .iter()
                .chain(plan.selected_characters.iter())
                .chain(plan.selected_skills.iter())
                .chain(plan.selected_references.iter())
                .map(String::as_str)
                .collect();
            verbatim_texts.retain(|uid, _| final_admitted.contains(uid.as_str()));
            dynamic_eval_unit_keys.retain(|uid, _| final_admitted.contains(uid.as_str()));
            pre_evaluated_unit_texts.retain(|uid, _| final_admitted.contains(uid.as_str()));
            trace
                .verbatim_spans_fetched
                .retain(|uid| final_admitted.contains(uid.as_str()));
        }
    }

    Ok(Step3PreparedState {
        raw_entry_by_key,
        dynamic_eval_unit_keys,
        pre_evaluated_unit_texts,
        verbatim_texts,
        overflow_degraded_compact_ids: HashSet::new(),
        forced_pointer_ids: HashSet::new(),
    })
}

fn plan_is_empty(plan: &ReconstructionPlan) -> bool {
    plan.selected_world_facts.is_empty()
        && plan.selected_characters.is_empty()
        && plan.selected_skills.is_empty()
        && plan.selected_references.is_empty()
}

fn collect_plan_unit_ids(plan: &ReconstructionPlan) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::<String>::new();
    for uid in plan
        .selected_world_facts
        .iter()
        .chain(plan.selected_characters.iter())
        .chain(plan.selected_skills.iter())
        .chain(plan.selected_references.iter())
    {
        if seen.insert(uid.clone()) {
            out.push(uid.clone());
        }
    }
    out
}

fn remove_units_from_plan(plan: &mut ReconstructionPlan, to_remove: &HashSet<String>) -> bool {
    let mut removed_any = false;
    for slot in [
        &mut plan.selected_world_facts,
        &mut plan.selected_characters,
        &mut plan.selected_skills,
        &mut plan.selected_references,
    ] {
        let before = slot.len();
        slot.retain(|uid| !to_remove.contains(uid));
        if slot.len() < before {
            removed_any = true;
        }
    }
    removed_any
}

fn rollback_root_tx(
    runtime_evaluator: Option<&dyn WorldEntryRuntimeEvaluator>,
    root_tx: Option<usize>,
) {
    if let (Some(evaluator), Some(tx)) = (runtime_evaluator, root_tx) {
        evaluator.rollback_transaction(tx);
    }
}

fn empty_brief_with_dropped(dropped_unit_ids: Vec<String>) -> RenderedSceneBrief {
    RenderedSceneBrief {
        text: String::new(),
        estimated_tokens: 0,
        included_unit_ids: Vec::new(),
        dropped_unit_ids,
        degraded_to_compact_ids: Vec::new(),
        degraded_to_pointer_ids: Vec::new(),
    }
}

fn strip_verbatim_provenance_suffix(provenance_tag: &str) -> String {
    if let Some((head, _)) = provenance_tag.split_once(" [verbatim ") {
        head.trim().to_string()
    } else {
        provenance_tag.to_string()
    }
}

fn expand_atomic_group_ids(
    sections: &PlannedBriefSections,
    seed_ids: &HashSet<String>,
) -> HashSet<String> {
    let mut expanded = seed_ids.clone();
    let mut touched_groups = HashSet::<&str>::new();
    let all_items = sections
        .mandatory_constraints
        .iter()
        .chain(sections.world_facts.iter())
        .chain(sections.present_characters.iter())
        .chain(sections.scene_craft_and_rules.iter())
        .chain(sections.reference_notes.iter());

    for item in all_items.clone() {
        if expanded.contains(&item.unit_id)
            && let Some(group) = item
                .atomic_group
                .as_deref()
                .map(str::trim)
                .filter(|g| !g.is_empty())
        {
            touched_groups.insert(group);
        }
    }
    if touched_groups.is_empty() {
        return expanded;
    }
    for item in all_items {
        if let Some(group) = item
            .atomic_group
            .as_deref()
            .map(str::trim)
            .filter(|g| !g.is_empty())
            && touched_groups.contains(group)
        {
            expanded.insert(item.unit_id.clone());
        }
    }
    expanded
}

fn evict_unit_ids_from_plan(
    plan: &mut ReconstructionPlan,
    prepared: &mut Step3PreparedState,
    victim_ids: &HashSet<String>,
    synthesized_source_unit_ids: &HashMap<String, Vec<String>>,
) -> bool {
    let mut plan_removals = HashSet::<String>::new();
    let mut changed = false;

    for uid in victim_ids {
        if let Some(src_ids) = synthesized_source_unit_ids.get(uid) {
            if plan.synthesized_craft_and_rules.take().is_some() {
                changed = true;
            }
            for src_id in src_ids {
                plan_removals.insert(src_id.clone());
            }
        } else {
            plan_removals.insert(uid.clone());
        }
    }

    if remove_units_from_plan(plan, &plan_removals) {
        changed = true;
    }
    for uid in &plan_removals {
        prepared.dynamic_eval_unit_keys.remove(uid);
        prepared.pre_evaluated_unit_texts.remove(uid);
        prepared.verbatim_texts.remove(uid);
        prepared.overflow_degraded_compact_ids.remove(uid);
        prepared.forced_pointer_ids.remove(uid);
    }
    changed
}

async fn finalize_included_sections_once(
    sections: &PlannedBriefSections,
    initial_brief: &RenderedSceneBrief,
    runtime_evaluated_texts: &HashMap<String, String>,
    evaluator: &dyn WorldEntryRuntimeEvaluator,
) -> Result<(PlannedBriefSections, HashSet<String>, bool), ApplicationError> {
    let included_set: HashSet<&str> = initial_brief
        .included_unit_ids
        .iter()
        .map(String::as_str)
        .collect();
    let degraded_compact_set: HashSet<&str> = initial_brief
        .degraded_to_compact_ids
        .iter()
        .map(String::as_str)
        .collect();
    let degraded_pointer_set: HashSet<&str> = initial_brief
        .degraded_to_pointer_ids
        .iter()
        .map(String::as_str)
        .collect();

    let mut finalized_sections = PlannedBriefSections::default();
    let mut emptied_ids = HashSet::<String>::new();
    let mut any_changed = false;

    let pairs = [
        (
            &sections.mandatory_constraints,
            &mut finalized_sections.mandatory_constraints,
        ),
        (&sections.world_facts, &mut finalized_sections.world_facts),
        (
            &sections.present_characters,
            &mut finalized_sections.present_characters,
        ),
        (
            &sections.scene_craft_and_rules,
            &mut finalized_sections.scene_craft_and_rules,
        ),
        (
            &sections.reference_notes,
            &mut finalized_sections.reference_notes,
        ),
    ];

    for (src_items, dst_items) in pairs {
        for item in src_items {
            if !included_set.contains(item.unit_id.as_str()) {
                continue;
            }
            let (base_text, provenance_tag) =
                if degraded_pointer_set.contains(item.unit_id.as_str()) {
                    (
                        item.pointer_stub.as_deref().unwrap_or(item.text.as_str()),
                        strip_verbatim_provenance_suffix(&item.provenance_tag),
                    )
                } else if degraded_compact_set.contains(item.unit_id.as_str()) {
                    (
                        item.fallback_compact_text
                            .as_deref()
                            .unwrap_or(item.text.as_str()),
                        strip_verbatim_provenance_suffix(&item.provenance_tag),
                    )
                } else {
                    (item.text.as_str(), item.provenance_tag.clone())
                };

            let already_macro_expanded = runtime_evaluated_texts.contains_key(&item.unit_id);
            let rendered = evaluator
                .finalize_unit_text(base_text, already_macro_expanded)
                .await?;
            if rendered.trim().is_empty() {
                emptied_ids.insert(item.unit_id.clone());
                continue;
            }
            if rendered != base_text {
                any_changed = true;
            }
            let token_estimate = estimate_tokens_fast(&rendered);
            dst_items.push(BriefItem {
                unit_id: item.unit_id.clone(),
                source_span: item.source_span.clone(),
                title: item.title.clone(),
                text: rendered,
                provenance_tag,
                priority: item.priority,
                token_estimate,
                atomic_group: item.atomic_group.clone(),
                fallback_compact_text: None,
                pointer_stub: None,
                is_primary_focus: item.is_primary_focus,
            });
        }
    }

    if !emptied_ids.is_empty() {
        emptied_ids = expand_atomic_group_ids(sections, &emptied_ids);
    }

    Ok((finalized_sections, emptied_ids, any_changed))
}

#[derive(Debug)]
struct AdmittedBriefGroup {
    unit_ids: Vec<String>,
    any_primary_focus: bool,
    max_priority: f32,
    section_rank: u8,
    sort_key: String,
    est_tokens: usize,
}

#[allow(clippy::too_many_arguments)]
fn shrink_plan_for_token_overflow(
    plan: &mut ReconstructionPlan,
    prepared: &mut Step3PreparedState,
    candidates_by_id: &HashMap<String, CandidateEval>,
    sections: &PlannedBriefSections,
    candidate_brief: &RenderedSceneBrief,
    initial_degraded_compact_set: &HashSet<&str>,
    initial_degraded_pointer_set: &HashSet<&str>,
    synthesized_source_unit_ids: &HashMap<String, Vec<String>>,
    actual_tokens: usize,
    budget: usize,
    remaining_iters: usize,
) -> bool {
    if remaining_iters == 0 {
        return false;
    }

    let included_set: HashSet<&str> = candidate_brief
        .included_unit_ids
        .iter()
        .map(String::as_str)
        .collect();
    if included_set.is_empty() {
        return false;
    }

    let mut groups_by_key = HashMap::<String, AdmittedBriefGroup>::new();
    let section_lists: [(u8, &[BriefItem]); 5] = [
        (4, &sections.mandatory_constraints),
        (2, &sections.world_facts),
        (3, &sections.present_characters),
        (0, &sections.scene_craft_and_rules),
        (1, &sections.reference_notes),
    ];

    for (section_rank, items) in section_lists {
        for item in items {
            if !included_set.contains(item.unit_id.as_str()) {
                continue;
            }
            let group_key = item
                .atomic_group
                .as_deref()
                .map(str::trim)
                .filter(|g| !g.is_empty())
                .map(|g| format!("grp:{g}"))
                .unwrap_or_else(|| format!("unit:{}", item.unit_id));
            let priority = if item.priority.is_finite() {
                item.priority
            } else {
                f32::NEG_INFINITY
            };
            let rendered_body_tokens =
                if initial_degraded_pointer_set.contains(item.unit_id.as_str()) {
                    item.pointer_stub
                        .as_deref()
                        .map(estimate_tokens_fast)
                        .unwrap_or(item.token_estimate)
                } else if initial_degraded_compact_set.contains(item.unit_id.as_str()) {
                    item.fallback_compact_text
                        .as_deref()
                        .map(estimate_tokens_fast)
                        .unwrap_or(item.token_estimate)
                } else {
                    item.token_estimate
                };
            let line_overhead = estimate_tokens_fast(&item.provenance_tag).saturating_add(4);
            let item_tokens = rendered_body_tokens.saturating_add(line_overhead).max(1);

            groups_by_key
                .entry(group_key)
                .and_modify(|g| {
                    g.unit_ids.push(item.unit_id.clone());
                    g.any_primary_focus |= item.is_primary_focus;
                    g.max_priority = g.max_priority.max(priority);
                    g.section_rank = g.section_rank.max(section_rank);
                    if item.unit_id < g.sort_key {
                        g.sort_key = item.unit_id.clone();
                    }
                    g.est_tokens = g.est_tokens.saturating_add(item_tokens);
                })
                .or_insert_with(|| AdmittedBriefGroup {
                    unit_ids: vec![item.unit_id.clone()],
                    any_primary_focus: item.is_primary_focus,
                    max_priority: priority,
                    section_rank,
                    sort_key: item.unit_id.clone(),
                    est_tokens: item_tokens,
                });
        }
    }

    let mut groups: Vec<AdmittedBriefGroup> = groups_by_key.into_values().collect();
    if groups.is_empty() {
        return false;
    }

    // Lowest-priority / non-primary-focus victims come first so higher-priority foreground
    // facts and characters are protected while preserving atomic-group all-or-nothing integrity.
    groups.sort_by(|a, b| {
        a.any_primary_focus
            .cmp(&b.any_primary_focus)
            .then_with(|| a.max_priority.total_cmp(&b.max_priority))
            .then_with(|| a.section_rank.cmp(&b.section_rank))
            .then_with(|| b.sort_key.cmp(&a.sort_key))
    });

    // Lock in already-dropped units and already-degraded LoD levels so freeing tokens in this
    // iteration can never be undone by backfilling dropped units or re-expanding degraded spans
    // on the next replay iteration.
    let mut represented_plan_ids: HashSet<String> =
        included_set.iter().map(|s| (*s).to_string()).collect();
    for inc_id in &candidate_brief.included_unit_ids {
        if let Some(src_ids) = synthesized_source_unit_ids.get(inc_id) {
            for src_id in src_ids {
                represented_plan_ids.insert(src_id.clone());
            }
        }
    }
    let already_dropped_plan_ids: HashSet<String> = collect_plan_unit_ids(plan)
        .into_iter()
        .filter(|uid| !represented_plan_ids.contains(uid))
        .collect();
    if !already_dropped_plan_ids.is_empty() {
        evict_unit_ids_from_plan(
            plan,
            prepared,
            &already_dropped_plan_ids,
            synthesized_source_unit_ids,
        );
    }
    for &uid in initial_degraded_compact_set {
        if prepared.verbatim_texts.remove(uid).is_some() {
            prepared
                .overflow_degraded_compact_ids
                .insert(uid.to_string());
        }
    }
    for &uid in initial_degraded_pointer_set {
        prepared.verbatim_texts.remove(uid);
        prepared.overflow_degraded_compact_ids.remove(uid);
        prepared.forced_pointer_ids.insert(uid.to_string());
    }

    // Translate real-tokenizer overflow into proportional fast-estimated tokens using the
    // observed real-to-fast ratio, applying a progressive safety margin ONLY as remaining
    // convergence iterations run low (never bulk-wiping `groups.len() - remaining_iters + 1`).
    let overflow_tokens = actual_tokens.saturating_sub(budget);
    let est_total = candidate_brief.estimated_tokens.max(1);
    let base_reclaim = ((overflow_tokens as u128)
        .saturating_mul(est_total as u128)
        .div_ceil(actual_tokens.max(1) as u128) as usize)
        .max(1);
    let safety_margin_pct: usize = match remaining_iters {
        5.. => 105, // 1.05x gentle safety margin while iterations are comfortable
        4 => 125,   // 1.25x
        3 => 150,   // 1.50x
        2 => 200,   // 2.00x
        1 => 400,   // 4.00x conservative step on final retry before fail-closed
        0 => return false,
    };
    let mut target_reclaim = ((base_reclaim as u128)
        .saturating_mul(safety_margin_pct as u128)
        .div_ceil(100) as usize)
        .max(1);
    if remaining_iters == 1 {
        let total_group_est: usize = groups.iter().map(|g| g.est_tokens).sum();
        target_reclaim = target_reclaim.max(total_group_est.div_ceil(2));
    }

    // Priority 1: Batch LoD-0 -> LoD-1 verbatim degradation from lowest to highest priority
    // (NEVER blocked by `groups.len() > remaining_iters`), degrading just enough non-dynamic
    // verbatim units to cover `target_reclaim` while keeping every unit admitted.
    let mut reclaimed_est = 0usize;
    let mut degraded_any = false;
    let mut degraded_savings_by_group = vec![0usize; groups.len()];

    'degrade_loop: for (group_idx, group) in groups.iter().enumerate() {
        for uid in &group.unit_ids {
            if reclaimed_est >= target_reclaim {
                break 'degrade_loop;
            }
            if prepared.dynamic_eval_unit_keys.contains_key(uid)
                || prepared.pre_evaluated_unit_texts.contains_key(uid)
                || initial_degraded_compact_set.contains(uid.as_str())
                || initial_degraded_pointer_set.contains(uid.as_str())
            {
                continue;
            }
            let Some(verbatim) = prepared.verbatim_texts.get(uid) else {
                continue;
            };
            let Some(cand) = candidates_by_id.get(uid) else {
                continue;
            };
            let verbatim_est = estimate_tokens_fast(verbatim);
            let compact_est = estimate_tokens_fast(&cand.unit.compact_text);
            if verbatim_est > compact_est {
                let delta_est = verbatim_est.saturating_sub(compact_est).max(1);
                prepared.verbatim_texts.remove(uid);
                prepared.overflow_degraded_compact_ids.insert(uid.clone());
                reclaimed_est = reclaimed_est.saturating_add(delta_est);
                degraded_savings_by_group[group_idx] =
                    degraded_savings_by_group[group_idx].saturating_add(delta_est);
                degraded_any = true;
            }
        }
    }

    if degraded_any && reclaimed_est >= target_reclaim {
        return true;
    }

    // Priority 2: Only after degradable verbatim spans are exhausted (or insufficient to cover
    // `target_reclaim`), evict lowest-priority atomic groups precisely until `target_reclaim`
    // is covered (at least 1 group when no verbatim degradation occurred to guarantee monotonic
    // convergence), without ever bulk-evicting down to `remaining_iters`.
    let mut victims = HashSet::<String>::new();
    let total_groups = groups.len();

    for (evicted_groups, group) in groups.into_iter().enumerate() {
        let made_progress = degraded_any || evicted_groups >= 1;
        if made_progress && (reclaimed_est >= target_reclaim || evicted_groups + 1 >= total_groups)
        {
            break;
        }
        for uid in group.unit_ids {
            victims.insert(uid);
        }
        let residual_est = group
            .est_tokens
            .saturating_sub(degraded_savings_by_group[evicted_groups])
            .max(1);
        reclaimed_est = reclaimed_est.saturating_add(residual_est);
    }

    let evicted_any = if victims.is_empty() {
        false
    } else {
        evict_unit_ids_from_plan(plan, prepared, &victims, synthesized_source_unit_ids)
    };
    degraded_any || evicted_any
}

/// Step 3B: Monotonic-shrinking, checkpointed deterministic replay convergence loop that
/// guarantees:
/// - Zero leaked dynamic EJS side effects from units dropped by budget/dedup/grouping/regex;
/// - Exactly ONE `finalize_unit_text` pass per admitted unit body BEFORE `<scene_brief>` XML
///   wrapping (never mutating XML tags or double-applying WorldInfo regex);
/// - Hard real-tokenizer token budget compliance (`actual_tokens <= budget`) without raw XML
///   truncation, keeping `admitted_entry_keys` strictly aligned with the final rendered brief.
#[allow(clippy::too_many_arguments)]
pub(super) async fn converge_and_render_scene_brief(
    plan: &mut ReconstructionPlan,
    prepared: &mut Step3PreparedState,
    candidates_by_id: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<EntryKey, Vec<String>>,
    explicitly_selected_ids: &HashSet<String>,
    budget: usize,
    runtime_evaluator: Option<&dyn WorldEntryRuntimeEvaluator>,
    trace: &mut WorldCompilerTurnTrace,
) -> Result<(RenderedSceneBrief, Vec<EntryKey>), ApplicationError> {
    if budget == 0 || plan_is_empty(plan) {
        return Ok((empty_brief_with_dropped(Vec::new()), Vec::new()));
    }

    let can_eval_dynamic_ejs = runtime_evaluator.is_some_and(|e| e.supports_dynamic_ejs());
    let initial_plan_unit_ids = collect_plan_unit_ids(plan);
    let root_tx = if can_eval_dynamic_ejs {
        runtime_evaluator.map(|e| e.begin_transaction())
    } else {
        None
    };
    let mut logged_rejected_dynamic_ids = HashSet::<String>::new();
    let mut logged_tokenizer_fallback = false;

    for iter in 0..MAX_CONVERGENCE_ITERS {
        if plan_is_empty(plan) {
            rollback_root_tx(runtime_evaluator, root_tx);
            return Ok((empty_brief_with_dropped(initial_plan_unit_ids), Vec::new()));
        }

        // 3a. Deterministic sequential dynamic EJS evaluation strictly over currently surviving
        //     dynamic representative units, enforcing infrastructure byte-size and whole-turn
        //     budget guards atomically (reject & roll back; never truncate mid-body).
        let mut runtime_evaluated_texts = HashMap::<String, String>::new();
        let mut evaluated_dynamic_units = Vec::<(String, EntryKey)>::new();
        let mut rejected_dynamic_ids = HashSet::<String>::new();

        let surviving_snapshot = collect_plan_unit_ids(plan);
        for unit_id in surviving_snapshot {
            if let Some(pre_text) = prepared.pre_evaluated_unit_texts.get(&unit_id) {
                let trimmed = pre_text.trim();
                match validate_dynamic_eval_text(trimmed, budget) {
                    Ok(()) => {
                        runtime_evaluated_texts.insert(unit_id, trimmed.to_string());
                    }
                    Err(reason) => {
                        rejected_dynamic_ids.insert(unit_id.clone());
                        if logged_rejected_dynamic_ids.insert(unit_id.clone()) {
                            trace
                                .diagnostics
                                .push(format_dynamic_eval_rejection_diagnostic(
                                    &unit_id, budget, reason,
                                ));
                        }
                    }
                }
                continue;
            }
            if can_eval_dynamic_ejs
                && let Some(entry_key) = prepared.dynamic_eval_unit_keys.get(&unit_id).cloned()
                && let Some(evaluator) = runtime_evaluator
                && let Some(raw_entry) = prepared.raw_entry_by_key.get(&entry_key)
            {
                let rendered = match evaluator.evaluate_entry(raw_entry).await {
                    Ok(text) => text,
                    Err(err) => {
                        rollback_root_tx(runtime_evaluator, root_tx);
                        return Err(err);
                    }
                };
                evaluated_dynamic_units.push((unit_id.clone(), entry_key));
                let trimmed = rendered.trim();
                match validate_dynamic_eval_text(trimmed, budget) {
                    Ok(()) => {
                        runtime_evaluated_texts.insert(unit_id, trimmed.to_string());
                    }
                    Err(reason) => {
                        rejected_dynamic_ids.insert(unit_id.clone());
                        if logged_rejected_dynamic_ids.insert(unit_id.clone()) {
                            trace
                                .diagnostics
                                .push(format_dynamic_eval_rejection_diagnostic(
                                    &unit_id, budget, reason,
                                ));
                        }
                    }
                }
            }
        }

        if !rejected_dynamic_ids.is_empty() {
            evict_unit_ids_from_plan(plan, prepared, &rejected_dynamic_ids, &HashMap::new());
            rollback_root_tx(runtime_evaluator, root_tx);
            continue;
        }

        // 3b. Build `PlannedBriefSections` and perform initial budgeted admission.
        let (sections, synthesized_source_keys, synthesized_source_unit_ids) =
            build_planned_brief_sections(
                plan,
                candidates_by_id,
                unit_ids_by_entry,
                explicitly_selected_ids,
                &prepared.verbatim_texts,
                &runtime_evaluated_texts,
                &prepared.forced_pointer_ids,
                budget,
            );
        let initial_brief = render_scene_brief(&sections, budget);
        let initial_included_set: HashSet<&str> = initial_brief
            .included_unit_ids
            .iter()
            .map(String::as_str)
            .collect();

        // 3c. Detect dynamic EJS side effects from units NOT admitted into `initial_brief`.
        let dropped_evaluated_dynamic_ids: HashSet<String> = evaluated_dynamic_units
            .iter()
            .filter(|(uid, _)| !initial_included_set.contains(uid.as_str()))
            .map(|(uid, _)| uid.clone())
            .collect();
        if !dropped_evaluated_dynamic_ids.is_empty() {
            evict_unit_ids_from_plan(
                plan,
                prepared,
                &dropped_evaluated_dynamic_ids,
                &synthesized_source_unit_ids,
            );
            rollback_root_tx(runtime_evaluator, root_tx);
            continue;
        }

        if initial_brief.text.trim().is_empty() {
            rollback_root_tx(runtime_evaluator, root_tx);
            return Ok((empty_brief_with_dropped(initial_plan_unit_ids), Vec::new()));
        }

        // 3d. Exactly ONE unit-level macro + WorldInfo regex pass BEFORE `<scene_brief>` XML
        //     wrapping on finalized admitted unit bodies.
        let initial_degraded_compact_ids = initial_brief.degraded_to_compact_ids.clone();
        let initial_degraded_pointer_ids = initial_brief.degraded_to_pointer_ids.clone();

        let (mut candidate_brief, active_sections) = if let Some(evaluator) = runtime_evaluator {
            let (finalized_sections, emptied_ids, any_changed) =
                match finalize_included_sections_once(
                    &sections,
                    &initial_brief,
                    &runtime_evaluated_texts,
                    evaluator,
                )
                .await
                {
                    Ok(res) => res,
                    Err(err) => {
                        rollback_root_tx(runtime_evaluator, root_tx);
                        return Err(err);
                    }
                };
            if !emptied_ids.is_empty() {
                evict_unit_ids_from_plan(
                    plan,
                    prepared,
                    &emptied_ids,
                    &synthesized_source_unit_ids,
                );
                rollback_root_tx(runtime_evaluator, root_tx);
                continue;
            }

            if any_changed {
                let mut finalized_brief = render_scene_brief(&finalized_sections, usize::MAX);
                let finalized_included_set: HashSet<&str> = finalized_brief
                    .included_unit_ids
                    .iter()
                    .map(String::as_str)
                    .collect();
                let dropped_after_finalize: HashSet<String> = initial_brief
                    .included_unit_ids
                    .iter()
                    .filter(|uid| !finalized_included_set.contains(uid.as_str()))
                    .cloned()
                    .collect();
                if !dropped_after_finalize.is_empty() {
                    let expanded_drops =
                        expand_atomic_group_ids(&sections, &dropped_after_finalize);
                    evict_unit_ids_from_plan(
                        plan,
                        prepared,
                        &expanded_drops,
                        &synthesized_source_unit_ids,
                    );
                    rollback_root_tx(runtime_evaluator, root_tx);
                    continue;
                }
                finalized_brief.degraded_to_compact_ids = initial_degraded_compact_ids
                    .iter()
                    .filter(|uid| finalized_included_set.contains(uid.as_str()))
                    .cloned()
                    .collect();
                finalized_brief.degraded_to_pointer_ids = initial_degraded_pointer_ids
                    .iter()
                    .filter(|uid| finalized_included_set.contains(uid.as_str()))
                    .cloned()
                    .collect();
                (finalized_brief, finalized_sections)
            } else {
                (initial_brief, sections)
            }
        } else {
            (initial_brief, sections)
        };

        // 3e. Real-tokenizer hard token budget gate (strictly no raw XML truncation).
        let actual_tokens = if let Some(evaluator) = runtime_evaluator {
            match evaluator
                .count_final_brief_tokens(&candidate_brief.text)
                .await
            {
                Some(BriefTokenCount::Exact(n)) => n,
                Some(BriefTokenCount::EstimatedFallback(est)) => {
                    if !logged_tokenizer_fallback {
                        logged_tokenizer_fallback = true;
                        if !trace
                            .diagnostics
                            .iter()
                            .any(|d| d == TOKENIZER_FALLBACK_DIAGNOSTIC)
                        {
                            trace
                                .diagnostics
                                .push(TOKENIZER_FALLBACK_DIAGNOSTIC.to_string());
                        }
                    }
                    est.saturating_mul(115).div_ceil(100)
                }
                None => candidate_brief.estimated_tokens,
            }
        } else {
            candidate_brief.estimated_tokens
        };

        if actual_tokens > budget {
            let initial_degraded_compact_set: HashSet<&str> = initial_degraded_compact_ids
                .iter()
                .map(String::as_str)
                .collect();
            let initial_degraded_pointer_set: HashSet<&str> = initial_degraded_pointer_ids
                .iter()
                .map(String::as_str)
                .collect();
            let remaining_iters = MAX_CONVERGENCE_ITERS.saturating_sub(iter + 1);
            let shrank = shrink_plan_for_token_overflow(
                plan,
                prepared,
                candidates_by_id,
                &active_sections,
                &candidate_brief,
                &initial_degraded_compact_set,
                &initial_degraded_pointer_set,
                &synthesized_source_unit_ids,
                actual_tokens,
                budget,
                remaining_iters,
            );
            rollback_root_tx(runtime_evaluator, root_tx);
            if !shrank {
                break;
            }
            continue;
        }

        // Terminal invariants: empty or zero-token brief must roll back and admit zero keys.
        if candidate_brief.text.trim().is_empty() || actual_tokens == 0 {
            rollback_root_tx(runtime_evaluator, root_tx);
            return Ok((empty_brief_with_dropped(initial_plan_unit_ids), Vec::new()));
        }

        let final_included_set: HashSet<&str> = candidate_brief
            .included_unit_ids
            .iter()
            .map(String::as_str)
            .collect();
        let mut final_dropped = Vec::<String>::new();
        let mut seen_dropped = HashSet::<String>::new();
        for uid in initial_plan_unit_ids
            .into_iter()
            .chain(candidate_brief.dropped_unit_ids)
        {
            if !final_included_set.contains(uid.as_str()) && seen_dropped.insert(uid.clone()) {
                final_dropped.push(uid);
            }
        }
        candidate_brief.dropped_unit_ids = final_dropped;
        candidate_brief.estimated_tokens = actual_tokens;

        for uid in &candidate_brief.included_unit_ids {
            if prepared.forced_pointer_ids.contains(uid) {
                if !candidate_brief.degraded_to_pointer_ids.contains(uid) {
                    candidate_brief.degraded_to_pointer_ids.push(uid.clone());
                }
                candidate_brief
                    .degraded_to_compact_ids
                    .retain(|id| id != uid);
            } else if prepared.overflow_degraded_compact_ids.contains(uid)
                && !candidate_brief.degraded_to_pointer_ids.contains(uid)
                && !candidate_brief.degraded_to_compact_ids.contains(uid)
            {
                candidate_brief.degraded_to_compact_ids.push(uid.clone());
            }
        }

        let admitted_entry_keys = collect_admitted_entry_keys(
            &candidate_brief.included_unit_ids,
            candidates_by_id,
            &synthesized_source_keys,
        );
        trace.brief_tokens = actual_tokens;
        trace.effective_token_ceiling = budget;
        trace.degraded_to_compact_count = candidate_brief.degraded_to_compact_ids.len();
        trace.degraded_to_pointer_count = candidate_brief.degraded_to_pointer_ids.len();

        return Ok((candidate_brief, admitted_entry_keys));
    }

    // Fail closed if convergence could not satisfy `actual_tokens <= budget` within bounded iters.
    rollback_root_tx(runtime_evaluator, root_tx);
    trace.diagnostics.push(format!(
        "planner convergence_budget_exhausted_failed_closed: exceeded {MAX_CONVERGENCE_ITERS} iterations under budget={budget}"
    ));
    Ok((empty_brief_with_dropped(initial_plan_unit_ids), Vec::new()))
}

#[allow(clippy::too_many_arguments)]
fn pick_deterministic_verbatim_targets(
    plan: &ReconstructionPlan,
    candidates: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<EntryKey, Vec<String>>,
    exclusivity_index: &AuthoritativeExclusivityIndex,
    dynamic_entry_keys: &HashSet<EntryKey>,
    signals: &QuerySignals,
    already_requested: &[String],
    auto_co_paired_core_ids: &HashSet<String>,
    rejected_ids: &HashSet<&str>,
    focused_sensory_books: &HashSet<String>,
) -> (Vec<String>, Vec<String>) {
    let already: HashSet<&str> = already_requested.iter().map(String::as_str).collect();
    let mut selected_pool = Vec::<(f32, String)>::new();
    let mut seen_pool = HashSet::<String>::new();

    let selected_ids: Vec<&String> = plan
        .selected_skills
        .iter()
        .chain(plan.selected_world_facts.iter())
        .chain(plan.selected_characters.iter())
        .chain(plan.selected_references.iter())
        .collect();

    let mut selected_entries = HashSet::<EntryKey>::new();
    let mut used_groups = HashMap::<String, EntryKey>::new();
    let mut any_selected_compressed = false;
    for uid in &selected_ids {
        if let Some(cand) = candidates.get(*uid) {
            let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
            let is_dynamic_entry = dynamic_entry_keys.contains(&entry_key);
            if !cand.unit.exclusive_group.is_empty() {
                used_groups
                    .entry(cand.unit.exclusive_group.clone())
                    .or_insert_with(|| entry_key.clone());
            }
            if is_gameplay_mechanics_unit(&cand.unit)
                && let Some(auth_groups) = exclusivity_index.entry_groups.get(&entry_key)
            {
                for group in auth_groups {
                    used_groups
                        .entry(group.clone())
                        .or_insert_with(|| entry_key.clone());
                }
            }
            if !is_dynamic_entry
                && !rejected_ids.contains(uid.as_str())
                && !cand.is_quarantined_ambiguous()
                && !cand.is_sensory_skill()
            {
                selected_entries.insert(entry_key);
            }
            if is_compressed_unit(&cand.unit)
                && !is_dynamic_entry
                && !unit_flagged_dynamic_ejs(&cand.unit)
                && !auto_co_paired_core_ids.contains(uid.as_str())
                && !rejected_ids.contains(uid.as_str())
            {
                any_selected_compressed = true;
                if !already.contains(uid.as_str()) && seen_pool.insert((*uid).clone()) {
                    let detail_boost = facet_detail_affinity(&cand.unit, &signals.user_lower);
                    selected_pool.push((cand.score + detail_boost, (*uid).clone()));
                }
            }
        }
    }

    if !selected_pool.is_empty() {
        selected_pool.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        return (
            selected_pool
                .into_iter()
                .take(2)
                .map(|(_, id)| id)
                .collect(),
            Vec::new(),
        );
    }

    if any_selected_compressed || !already.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let mut sibling_pool = Vec::<(f32, String)>::new();
    for entry_key in selected_entries {
        if dynamic_entry_keys.contains(&entry_key) {
            continue;
        }
        if let Some(siblings) = unit_ids_by_entry.get(&entry_key) {
            for sib_id in siblings {
                if already.contains(sib_id.as_str())
                    || rejected_ids.contains(sib_id.as_str())
                    || !seen_pool.insert(sib_id.clone())
                {
                    continue;
                }
                if let Some(cand) = candidates.get(sib_id)
                    && is_compressed_unit(&cand.unit)
                    && !unit_flagged_dynamic_ejs(&cand.unit)
                    && !is_gameplay_mechanics_unit(&cand.unit)
                    && !cand.is_quarantined_ambiguous()
                    && !cand.is_sensory_skill()
                    && is_candidate_admissible(cand, focused_sensory_books).is_ok()
                {
                    let detail_boost = facet_detail_affinity(&cand.unit, &signals.user_lower);
                    if detail_boost > 0.0 {
                        sibling_pool.push((cand.score + detail_boost, sib_id.clone()));
                    }
                }
            }
        }
    }

    sibling_pool.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    let mut chosen_siblings = Vec::<String>::new();
    for (_, sib_id) in sibling_pool {
        if chosen_siblings.len() >= 2 {
            break;
        }
        let Some(cand) = candidates.get(&sib_id) else {
            continue;
        };
        let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
        if !cand.unit.exclusive_group.is_empty() {
            if let Some(winner) = used_groups.get(&cand.unit.exclusive_group)
                && exclusivity_index.conflicts(&cand.unit.exclusive_group, winner, &entry_key)
            {
                continue;
            }
            used_groups
                .entry(cand.unit.exclusive_group.clone())
                .or_insert(entry_key);
        }
        chosen_siblings.push(sib_id);
    }
    (Vec::new(), chosen_siblings)
}

fn facet_detail_affinity(unit: &CompiledUnit, user_lower: &str) -> f32 {
    let mut boost = 0.0_f32;
    if unit.facet == "outfit"
        && contains_any_cue(
            user_lower,
            &["礼服", "衣", "裙", "服装", "着装", "配饰", "outfit"],
        )
    {
        boost += 2.0;
    }
    if unit.facet == "voice" && contains_any_cue(user_lower, &["台词", "原话", "口癖", "quote"])
    {
        boost += 2.0;
    }
    if unit.facet == "abilities"
        && contains_any_cue(
            user_lower,
            &["武器", "装备", "技能", "编号", "型号", "参数"],
        )
    {
        boost += 1.5;
    }
    if unit.facet == "mechanics"
        && contains_any_cue(user_lower, &["规则", "数值", "条款", "判定", "具体"])
    {
        boost += 1.5;
    }
    boost
}

type BuiltBriefSections = (
    PlannedBriefSections,
    HashMap<String, Vec<EntryKey>>,
    HashMap<String, Vec<String>>,
);

#[allow(clippy::too_many_arguments)]
fn build_planned_brief_sections(
    plan: &ReconstructionPlan,
    candidates: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<EntryKey, Vec<String>>,
    explicitly_selected_ids: &HashSet<String>,
    verbatim_texts: &HashMap<String, String>,
    runtime_evaluated_texts: &HashMap<String, String>,
    forced_pointer_ids: &HashSet<String>,
    budget: usize,
) -> BuiltBriefSections {
    let mut sections = PlannedBriefSections::default();
    let mut synthesized_source_keys = HashMap::<String, Vec<EntryKey>>::new();
    let mut synthesized_source_unit_ids = HashMap::<String, Vec<String>>::new();

    for uid in &plan.selected_world_facts {
        if let Some(item) = build_brief_item(
            uid,
            candidates,
            unit_ids_by_entry,
            explicitly_selected_ids,
            verbatim_texts,
            runtime_evaluated_texts,
            forced_pointer_ids,
            budget,
            0.0,
        ) {
            sections.world_facts.push(item);
        }
    }

    let mut char_entry_max_score = HashMap::<EntryKey, f32>::new();
    for uid in &plan.selected_characters {
        if let Some(cand) = candidates.get(uid) {
            let key = (cand.unit.book_name.clone(), cand.unit.uid);
            char_entry_max_score
                .entry(key)
                .and_modify(|s| *s = s.max(cand.score))
                .or_insert(cand.score);
        }
    }
    for uid in &plan.selected_characters {
        let priority_bonus = candidates
            .get(uid)
            .filter(|cand| cand.unit.facet == "core")
            .and_then(|cand| {
                let entry_max = char_entry_max_score
                    .get(&(cand.unit.book_name.clone(), cand.unit.uid))
                    .copied()?;
                (entry_max > cand.score).then_some((entry_max - cand.score) + 0.05)
            })
            .unwrap_or(0.0);
        if let Some(item) = build_brief_item(
            uid,
            candidates,
            unit_ids_by_entry,
            explicitly_selected_ids,
            verbatim_texts,
            runtime_evaluated_texts,
            forced_pointer_ids,
            budget,
            priority_bonus,
        ) {
            sections.present_characters.push(item);
        }
    }

    for uid in &plan.selected_references {
        if let Some(item) = build_brief_item(
            uid,
            candidates,
            unit_ids_by_entry,
            explicitly_selected_ids,
            verbatim_texts,
            runtime_evaluated_texts,
            forced_pointer_ids,
            budget,
            0.0,
        ) {
            sections.reference_notes.push(item);
        }
    }

    let mut turn_contract_skills = Vec::<&String>::new();
    let mut mechanics_skills = Vec::<&String>::new();
    let mut style_verbatim_skills = Vec::<&String>::new();
    let mut style_non_verbatim_skills = Vec::<&String>::new();

    for id in &plan.selected_skills {
        let Some(cand) = candidates.get(id) else {
            continue;
        };
        if is_turn_contract_unit(&cand.unit) {
            turn_contract_skills.push(id);
        } else if is_gameplay_mechanics_unit(&cand.unit) {
            mechanics_skills.push(id);
        } else if verbatim_texts.contains_key(id) || runtime_evaluated_texts.contains_key(id) {
            style_verbatim_skills.push(id);
        } else {
            style_non_verbatim_skills.push(id);
        }
    }

    // Route mandatory turn contracts to top primacy `<mandatory_constraints>`.
    for uid in turn_contract_skills {
        if let Some(item) = build_brief_item(
            uid,
            candidates,
            unit_ids_by_entry,
            explicitly_selected_ids,
            verbatim_texts,
            runtime_evaluated_texts,
            forced_pointer_ids,
            budget,
            0.65,
        ) {
            sections.mandatory_constraints.push(item);
        }
    }

    let mut mechanics_entry_max_score = HashMap::<EntryKey, f32>::new();
    let mut explicit_module_keys_by_entry = HashMap::<EntryKey, HashSet<String>>::new();
    for uid in &mechanics_skills {
        if let Some(cand) = candidates.get(*uid) {
            let key = (cand.unit.book_name.clone(), cand.unit.uid);
            mechanics_entry_max_score
                .entry(key.clone())
                .and_modify(|s| *s = s.max(cand.score))
                .or_insert(cand.score);
            if explicitly_selected_ids.contains(*uid) {
                explicit_module_keys_by_entry
                    .entry(key)
                    .or_default()
                    .insert(module_scope_key(&cand.unit));
            }
        }
    }
    let mut mechanics_entry_order = HashMap::<EntryKey, usize>::new();
    for uid in mechanics_skills {
        if let Some(cand) = candidates.get(uid) {
            let key = (cand.unit.book_name.clone(), cand.unit.uid);
            let entry_max = mechanics_entry_max_score
                .get(&key)
                .copied()
                .unwrap_or(cand.score);
            let is_compact =
                is_compact_atomic_mechanics_entry(&key, candidates, unit_ids_by_entry, budget);
            let first_mech_id =
                first_mechanics_unit_id_for_entry(&key, candidates, unit_ids_by_entry);
            let is_first = first_mech_id == Some(uid.as_str());
            let unit_module_key = module_scope_key(&cand.unit);
            let is_core_module = is_first
                || first_mech_id
                    .and_then(|id| candidates.get(id))
                    .is_some_and(|c| module_scope_key(&c.unit) == unit_module_key);
            let is_explicit_module = explicit_module_keys_by_entry
                .get(&key)
                .is_some_and(|keys| keys.contains(&unit_module_key));
            let counter = mechanics_entry_order.entry(key).or_insert(0);
            let order_idx = *counter;
            *counter += 1;
            let boost = if is_compact || is_core_module || is_explicit_module {
                (entry_max - cand.score).max(0.0) + 0.5 - (order_idx as f32 * 0.001)
            } else {
                0.25 - (order_idx as f32 * 0.001)
            };
            if let Some(item) = build_brief_item(
                uid,
                candidates,
                unit_ids_by_entry,
                explicitly_selected_ids,
                verbatim_texts,
                runtime_evaluated_texts,
                forced_pointer_ids,
                budget,
                boost,
            ) {
                sections.scene_craft_and_rules.push(item);
            }
        }
    }

    for uid in style_verbatim_skills {
        if let Some(item) = build_brief_item(
            uid,
            candidates,
            unit_ids_by_entry,
            explicitly_selected_ids,
            verbatim_texts,
            runtime_evaluated_texts,
            forced_pointer_ids,
            budget,
            0.25,
        ) {
            sections.scene_craft_and_rules.push(item);
        }
    }

    if let Some(ref synthesized) = plan.synthesized_craft_and_rules
        && style_non_verbatim_skills.len() >= 2
        && let Some(first_eval) = candidates.get(style_non_verbatim_skills[0])
    {
        let mut prov_tags = Vec::with_capacity(style_non_verbatim_skills.len());
        let mut merged_keys = Vec::with_capacity(style_non_verbatim_skills.len());
        let mut merged_unit_ids = Vec::with_capacity(style_non_verbatim_skills.len());
        for id in &style_non_verbatim_skills {
            if let Some(c) = candidates.get(*id) {
                prov_tags.push(format!("{}#{}", c.unit.book_name, c.unit.uid));
                merged_keys.push((c.unit.book_name.clone(), c.unit.uid));
                merged_unit_ids.push((*id).clone());
            }
        }
        let synth_id = format!("synthesized:{}", first_eval.unit.unit_id);
        synthesized_source_keys.insert(synth_id.clone(), merged_keys);
        synthesized_source_unit_ids.insert(synth_id.clone(), merged_unit_ids);
        let text = synthesized.clone();
        let token_estimate = estimate_tokens_fast(&text);
        sections.scene_craft_and_rules.push(BriefItem {
            unit_id: synth_id,
            source_span: first_eval.unit.source_span(),
            title: "Scene Craft & Rules".to_string(),
            text,
            provenance_tag: prov_tags.join(", "),
            priority: first_eval.score.max(1.0),
            token_estimate,
            atomic_group: None,
            fallback_compact_text: None,
            pointer_stub: None,
            is_primary_focus: false,
        });
    } else {
        for uid in style_non_verbatim_skills {
            if let Some(item) = build_brief_item(
                uid,
                candidates,
                unit_ids_by_entry,
                explicitly_selected_ids,
                verbatim_texts,
                runtime_evaluated_texts,
                forced_pointer_ids,
                budget,
                0.0,
            ) {
                sections.scene_craft_and_rules.push(item);
            }
        }
    }

    (
        sections,
        synthesized_source_keys,
        synthesized_source_unit_ids,
    )
}

#[allow(clippy::too_many_arguments)]
fn build_brief_item(
    unit_id: &str,
    candidates: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<EntryKey, Vec<String>>,
    explicitly_selected_ids: &HashSet<String>,
    verbatim_texts: &HashMap<String, String>,
    runtime_evaluated_texts: &HashMap<String, String>,
    forced_pointer_ids: &HashSet<String>,
    budget: usize,
    priority_bonus: f32,
) -> Option<BriefItem> {
    let eval = candidates.get(unit_id)?;
    let has_runtime_eval = runtime_evaluated_texts.contains_key(unit_id);
    let is_forced_pointer = !has_runtime_eval && forced_pointer_ids.contains(unit_id);
    let has_verbatim = !is_forced_pointer && verbatim_texts.contains_key(unit_id);
    let (text, provenance_tag, verbatim_bonus) =
        if let Some(evaluated) = runtime_evaluated_texts.get(unit_id) {
            (
                evaluated.clone(),
                format!("{}#{} [runtime_ejs]", eval.unit.book_name, eval.unit.uid),
                1.0,
            )
        } else if is_forced_pointer {
            (
                format!(
                    "[索引指针: {} | 可按需展开原文 {}..{}]",
                    eval.unit.title, eval.unit.byte_start, eval.unit.byte_end
                ),
                format!("{}#{}", eval.unit.book_name, eval.unit.uid),
                0.0,
            )
        } else if let Some(verbatim) = verbatim_texts.get(unit_id) {
            (
                verbatim.clone(),
                format!(
                    "{}#{} [verbatim {}..{}]",
                    eval.unit.book_name, eval.unit.uid, eval.unit.byte_start, eval.unit.byte_end
                ),
                1.2,
            )
        } else {
            (
                eval.unit.compact_text.clone(),
                format!("{}#{}", eval.unit.book_name, eval.unit.uid),
                0.0,
            )
        };
    let token_estimate = estimate_tokens_fast(&text);
    let entry_key = (eval.unit.book_name.clone(), eval.unit.uid);
    let is_turn_contract = is_turn_contract_unit(&eval.unit);
    let is_mechanics = is_gameplay_mechanics_unit(&eval.unit);
    let is_first_mechanics_unit = is_mechanics
        && first_mechanics_unit_id_for_entry(&entry_key, candidates, unit_ids_by_entry)
            == Some(unit_id);
    let atomic_group = if is_mechanics {
        if is_compact_atomic_mechanics_entry(&entry_key, candidates, unit_ids_by_entry, budget) {
            Some(format!(
                "mechanics:{}#{}",
                eval.unit.book_name, eval.unit.uid
            ))
        } else {
            Some(format!(
                "mechanics_mod:{}#{}::{}",
                eval.unit.book_name,
                eval.unit.uid,
                module_scope_key(&eval.unit)
            ))
        }
    } else {
        None
    };

    // Never fall back to unevaluated dynamic EJS marker text or pointer stubs when LoD degrades:
    // dynamic entries must either emit their evaluated text or be dropped & rolled back cleanly.
    let fallback_compact_text =
        (!has_runtime_eval && has_verbatim).then(|| eval.unit.compact_text.clone());
    let pointer_stub = (!has_runtime_eval && !is_forced_pointer).then(|| {
        format!(
            "[索引指针: {} | 可按需展开原文 {}..{}]",
            eval.unit.title, eval.unit.byte_start, eval.unit.byte_end
        )
    });
    let is_primary_focus = if is_turn_contract {
        true
    } else if is_mechanics {
        explicitly_selected_ids.contains(unit_id) || is_first_mechanics_unit
    } else {
        explicitly_selected_ids.contains(unit_id)
            || eval.source_contract_referenced
            || eval.has_reason(CandidateReason::ExactKey)
            || eval.has_reason(CandidateReason::DependencyClosure)
            || eval.lexical_evidence >= 1.4
            || eval.multi_facet_converged
    };
    let contract_ref_bonus = if eval.source_contract_referenced {
        0.35
    } else {
        0.0
    };

    Some(BriefItem {
        unit_id: eval.unit.unit_id.clone(),
        source_span: eval.unit.source_span(),
        title: eval.unit.title.clone(),
        text,
        provenance_tag,
        priority: eval.score + priority_bonus + verbatim_bonus + contract_ref_bonus,
        token_estimate,
        atomic_group,
        fallback_compact_text,
        pointer_stub,
        is_primary_focus,
    })
}

pub(super) fn collect_admitted_entry_keys(
    included_unit_ids: &[String],
    candidates: &HashMap<String, CandidateEval>,
    synthesized_source_keys: &HashMap<String, Vec<EntryKey>>,
) -> Vec<EntryKey> {
    let mut out = Vec::<EntryKey>::new();
    let mut seen = HashSet::<EntryKey>::new();

    for unit_id in included_unit_ids {
        if let Some(synth_keys) = synthesized_source_keys.get(unit_id) {
            for key in synth_keys {
                if seen.insert(key.clone()) {
                    out.push(key.clone());
                }
            }
            continue;
        }
        if let Some(cand) = candidates.get(unit_id) {
            let key = (cand.unit.book_name.clone(), cand.unit.uid);
            if seen.insert(key.clone()) {
                out.push(key);
            }
        }
    }

    out
}

pub(super) fn safe_response_preview(raw: &str, max_chars: usize) -> String {
    let sanitized = sanitize_text_for_log(raw);
    if sanitized.chars().count() <= max_chars {
        return sanitized;
    }
    let mut out: String = sanitized
        .chars()
        .take(max_chars.saturating_sub(1))
        .collect();
    out.push('…');
    out
}
