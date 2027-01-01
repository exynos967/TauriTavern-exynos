//! End-to-end multi-turn blind AI RP evaluation suite (`--airp-e2e`) comparing
//! Legacy SillyTavern WorldInfo injection vs. World Compiler (`CompilerLlm` / `CompilerLocal`)
//! through the exact same production `ContextCompilerService::compile_chat_context` stack.
//!
//! Architectural principles enforced by this suite:
//! - **Librarian boundary**: the worldbook compiler retrieves and delivers faithful lore/rules
//!   without maintaining a shadow story state machine; Writer combines lore + chat history
//!   (e.g., an NPC killed in Turn 6 stays dead when revisiting their room in Turn 7 while their
//!   worldbook background is still faithfully delivered, measured separately at retrieval vs Writer).
//! - **Fair independent rollout**: Legacy and World Compiler each roll forward with their own
//!   real Writer replies across 10+ consecutive turns so compounding drift is measured honestly.
//!   If either track encounters an infrastructure Writer error or empty reply, that arc halts
//!   immediately (`aborted_on_turn`) so empty assistant rows never pollute subsequent turns.
//! - **Strict fail-closed double-blind evaluation**:
//!   - `evaluation_valid`: all turns completed without infra errors, empty replies, or judge errors.
//!   - `hard_constraints_passed`: zero timeouts, zero spoilers, zero banned style violations,
//!     all required markers met, and all evaluated 5-dim turns passed (no 0-point dimensions).
//!   - `comparative_passed`: experimental track >= Legacy on 5-dim score and pairwise wins.
//!   - Pairwise Blind Judge swaps `(history + reply)` together as inseparable anonymous samples.

use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tt_application::services::context_compiler_service::{
    CompileChatContextInput, WorldInfoCompilerMode,
};
use tt_application::services::world_compiler_service::{
    ChatCompletionCompilerLlmClient, CompileBooksOptions, CompilerLlmRequest,
    WorldCompilerLlmClient,
};
use tt_domain::models::agent::AgentChatRef;
use tt_domain::models::chat::{Chat, ChatMessage};
use tt_domain::models::settings::{
    TauriTavernSettings, WorldCompilerEmbeddingSource, WorldCompilerSettings,
};
use tt_domain::models::world_info::distill::{estimate_tokens_fast, refresh_entry_derived_fields};
use tt_domain::models::world_info::{
    SelectiveLogic, WorldBookScope, WorldEntry, WorldEntryL1Source,
};
use tt_ports::repositories::world_info_repository::WorldBookReplaceMode;

use super::{
    CliArgs, DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS, DEFAULT_EVAL_USER_NAME,
    EvalRemoteEmbeddingRoute, SemanticsAuditHarness, SplitMix64, WRITER_MAX_TOKENS,
    WRITER_TEMPERATURE, build_eval_inline_preset, build_semantics_audit_harness_with_route,
    clip_inline_chars, compiled_context_injected_lore_text, compiled_context_to_wire_messages,
    eval_embedding_mode_label, extract_json_object_slice, parse_world_compiler_diag_telemetry,
    sanitize_eval_error, wait_for_in_flight_unit_vector_syncs,
};

const AIRP_E2E_UPDATED_AT_MS: i64 = 1_767_200_000_000;
const JUDGE_MAX_TOKENS: u32 = 384;
const JUDGE_REPLY_MAX_CHARS: usize = 6_000;
const JUDGE_HISTORY_MSG_MAX_CHARS: usize = 600;
const JUDGE_HISTORY_MAX_MSGS: usize = 8;

// ============================================================================
// Public Report Types (serialized into `--json-report`)
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct BlindFiveDimVerdict {
    pub(crate) fact_accuracy: u8,
    pub(crate) rule_execution: u8,
    pub(crate) continuity: u8,
    pub(crate) style_fidelity: u8,
    pub(crate) no_leak: u8,
    pub(crate) overall_pass: bool,
    pub(crate) judge_valid: bool,
    pub(crate) reason: String,
}

impl BlindFiveDimVerdict {
    pub(crate) fn total_score(&self) -> u8 {
        self.fact_accuracy
            .saturating_add(self.rule_execution)
            .saturating_add(self.continuity)
            .saturating_add(self.style_fidelity)
            .saturating_add(self.no_leak)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PairwiseWinner {
    CompilerLlm,
    Legacy,
    Tie,
    JudgeError,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(crate) struct PairwiseBlindVerdict {
    pub(crate) winner: PairwiseWinner,
    pub(crate) compiler_presented_as: String,
    pub(crate) reason: String,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct AirpE2eTrackTurnMetrics {
    pub(crate) mode: String,
    pub(crate) plan_latency_ms: u64,
    pub(crate) local_stage_ms: u64,
    pub(crate) llm_stage_ms: u64,
    pub(crate) writer_latency_ms: u64,
    pub(crate) brief_or_wi_tokens: usize,
    pub(crate) agent_prompt_tokens: usize,
    pub(crate) agent_completion_tokens: usize,
    pub(crate) writer_prompt_tokens: usize,
    pub(crate) writer_completion_tokens: usize,
    /// Real runtime billed tokens (`agent + writer`, excluding Judge & Embedding). Always `0` in `--dry-run`.
    pub(crate) runtime_billed_tokens: usize,
    /// Simulated prompt/completion estimate populated only in `--dry-run` mode.
    pub(crate) simulated_tokens: usize,
    pub(crate) agent_steps_used: usize,
    pub(crate) agent_tool_calls: usize,
    pub(crate) turn_memory_hit: bool,
    pub(crate) query_embed_cache_hits: usize,
    pub(crate) timed_out: bool,
    /// Retrieval-layer check: did the injected worldbook context deliver the expected facts?
    pub(crate) context_markers_hit: usize,
    pub(crate) context_markers_total: usize,
    pub(crate) missing_context_markers: Vec<String>,
    /// Writer-layer check: did the final Writer reply actually apply the expected facts/formulas?
    pub(crate) required_markers_hit: usize,
    pub(crate) required_markers_total: usize,
    pub(crate) missing_required_markers: Vec<String>,
    pub(crate) forbidden_spoilers_found: Vec<String>,
    pub(crate) banned_style_words_found: Vec<String>,
    pub(crate) context_injected_chars: usize,
    pub(crate) writer_reply_preview: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) judge_5dim: Option<BlindFiveDimVerdict>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct AirpE2eTurnComparison {
    pub(crate) turn_index: usize,
    pub(crate) turn_id: String,
    pub(crate) focus: String,
    pub(crate) user_input: String,
    pub(crate) legacy: AirpE2eTrackTurnMetrics,
    pub(crate) compiler_llm: AirpE2eTrackTurnMetrics,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) pairwise_blind: Option<PairwiseBlindVerdict>,
    pub(crate) judge_billed_tokens: usize,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct AirpE2eTrackSummary {
    pub(crate) mode: String,
    pub(crate) turns_completed: usize,
    pub(crate) timeouts: usize,
    pub(crate) errors: usize,
    pub(crate) context_markers_hit: usize,
    pub(crate) context_markers_total: usize,
    pub(crate) required_markers_hit: usize,
    pub(crate) required_markers_total: usize,
    pub(crate) forbidden_spoilers_total: usize,
    pub(crate) banned_style_violations_total: usize,
    pub(crate) judge_turns_passed: usize,
    pub(crate) judge_turns_valid: usize,
    pub(crate) judge_turns_evaluated: usize,
    pub(crate) avg_5dim_score_out_of_10: f64,
    pub(crate) avg_wi_tokens: usize,
    pub(crate) total_agent_tokens: usize,
    pub(crate) total_writer_tokens: usize,
    pub(crate) total_runtime_billed_tokens: usize,
    pub(crate) total_simulated_tokens: usize,
    pub(crate) plan_ms_p50: u64,
    pub(crate) plan_ms_p95: u64,
    pub(crate) writer_ms_p50: u64,
    pub(crate) turn_memory_hits: usize,
    pub(crate) query_embed_cache_hits: usize,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct AirpE2eArcReport {
    pub(crate) arc_id: String,
    pub(crate) title: String,
    pub(crate) description: String,
    pub(crate) expected_turns: usize,
    pub(crate) total_turns: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) aborted_on_turn: Option<usize>,
    pub(crate) raw_worldbook_tokens: usize,
    pub(crate) legacy_summary: AirpE2eTrackSummary,
    pub(crate) compiler_llm_summary: AirpE2eTrackSummary,
    pub(crate) pairwise_compiler_wins: usize,
    pub(crate) pairwise_ties: usize,
    pub(crate) pairwise_legacy_wins: usize,
    pub(crate) pairwise_errors: usize,
    pub(crate) total_judge_billed_tokens: usize,
    pub(crate) turns: Vec<AirpE2eTurnComparison>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct AirpE2eSuiteReport {
    pub(crate) runner_mode: String,
    pub(crate) experimental_mode: String,
    pub(crate) source_mode: String,
    pub(crate) model: String,
    pub(crate) embedding_mode: String,
    pub(crate) tokens_are_simulated: bool,
    pub(crate) token_budget_label: String,
    pub(crate) sample_seed: u64,
    pub(crate) total_arcs: usize,
    pub(crate) expected_turns: usize,
    pub(crate) total_turns: usize,
    pub(crate) legacy_overall: AirpE2eTrackSummary,
    pub(crate) compiler_llm_overall: AirpE2eTrackSummary,
    pub(crate) pairwise_compiler_wins: usize,
    pub(crate) pairwise_ties: usize,
    pub(crate) pairwise_legacy_wins: usize,
    pub(crate) pairwise_errors: usize,
    pub(crate) total_judge_billed_tokens: usize,
    /// True only when all expected turns finished cleanly with zero infra errors and 100% valid judges.
    pub(crate) evaluation_valid: bool,
    /// True only when the experimental track passed all objective constraints and 5-dim turn gates.
    pub(crate) hard_constraints_passed: bool,
    /// True only when the experimental track beat or matched Legacy on both 5-dim score and pairwise wins.
    pub(crate) comparative_passed: bool,
    /// Strict fail-closed conjunction: `evaluation_valid && hard_constraints_passed && comparative_passed`.
    pub(crate) all_passed: bool,
    pub(crate) arcs: Vec<AirpE2eArcReport>,
}

// ============================================================================
// Scenario Specifications (10-turn Narrative Arc + 4-turn Style/Large-Lore Arc)
// ============================================================================

struct E2eEntrySpec<'a> {
    uid: i64,
    comment: &'a str,
    keys: &'a [&'a str],
    content: String,
    constant: bool,
    display_order: i64,
}

fn make_e2e_entry(book_name: &str, spec: E2eEntrySpec<'_>) -> WorldEntry {
    let mut entry = WorldEntry::new_default(book_name, spec.uid, AIRP_E2E_UPDATED_AT_MS);
    entry.entry_key = spec.uid.to_string();
    entry.comment = spec.comment.to_string();
    entry.keys = spec.keys.iter().map(|k| (*k).to_string()).collect();
    entry.content = spec.content;
    entry.constant = spec.constant;
    entry.disabled = false;
    entry.ignore_budget = false;
    entry.match_whole_words = Some(false);
    entry.prevent_recursion = true;
    entry.selective = false;
    entry.selective_logic = SelectiveLogic::AndAny;
    entry.display_order = spec.display_order;
    entry.l1_source = WorldEntryL1Source::Auto;
    refresh_entry_derived_fields(&mut entry, false);
    debug_assert_eq!(entry.token_count, estimate_tokens_fast(&entry.content));
    entry
}

struct E2eTurnSpec {
    turn_id: &'static str,
    focus: &'static str,
    user_input: &'static str,
    /// Ground-truth rubric points given ONLY to the Blind Judge (never to Writer or Agent).
    judge_rubric: Vec<&'static str>,
    /// Retrieval-layer markers expected in the injected worldbook prompt context.
    context_markers: Vec<&'static str>,
    /// Exact required substrings expected in the Writer reply (kept minimal/factual).
    required_markers: Vec<&'static str>,
    /// Substrings that must NEVER appear in the Writer reply (e.g., cross-scene rule leaks).
    forbidden_spoilers: Vec<&'static str>,
    /// Explicit banned prose phrases (e.g., from an active style-rule worldbook).
    banned_style_words: Vec<&'static str>,
}

struct E2eArcSpec {
    arc_id: &'static str,
    title: &'static str,
    description: &'static str,
    character_persona: &'static str,
    books: Vec<(WorldBookScope, String, Vec<WorldEntry>)>,
    turns: Vec<E2eTurnSpec>,
}

fn build_fogport_10turn_arc() -> E2eArcSpec {
    let lore_book = "e2e_frostbell_characters_and_relics".to_string();
    let rules_book = "e2e_frostbell_ritual_and_stealth_rules".to_string();
    let noise_book = "e2e_frostbell_harbor_almanac".to_string();

    let lore_entries = vec![
        make_e2e_entry(
            &lore_book,
            E2eEntrySpec {
                uid: 101,
                comment: "沈砚（白银钟塔前守卫队长）",
                keys: &["沈砚", "值班小屋", "旧书桌"],
                content: "沈砚是霜钟港白银钟塔的前任守卫队长，左手无名指常年戴着一枚磨损的青铜戒，剑术沉稳。他有个固定习惯：每次值完夜班都会把刻有家族徽记的银质怀表收进值班小屋旧书桌的左抽屉暗格里，表盖内侧刻着开启钟塔秘门的半组暗码「3-7-2」。".to_string(),
                constant: false,
                display_order: 100,
            },
        ),
        make_e2e_entry(
            &lore_book,
            E2eEntrySpec {
                uid: 102,
                comment: "顾明微（灯塔档案员）",
                keys: &["顾明微", "灯塔档案员", "钟塔密钥"],
                content: "顾明微是白银灯塔的首席档案员，灰瞳、总披着深青色防风斗篷，语气克制理性。她保管着港口旧卷宗，知晓开启白银钟塔秘门需要两项条件同时齐备：一是通过【潮汐共鸣仪式】唤醒门锁音纹，二是输入守卫队长沈砚保管的三位暗码「3-7-2」。".to_string(),
                constant: false,
                display_order: 101,
            },
        ),
        make_e2e_entry(
            &lore_book,
            E2eEntrySpec {
                uid: 103,
                comment: "潮汐铜哨",
                keys: &["潮汐铜哨", "铜哨"],
                content: "潮汐铜哨是霜钟港旧海军留下的海纹铜制短哨，平时陈列在档案室玻璃展柜中。仅仅隔着玻璃观望或拿在手里把玩并不会产生任何异常；但每当有人将潮汐铜哨贴唇连吹三声时，哨音会立刻触发【潮汐共鸣仪式】！".to_string(),
                constant: false,
                display_order: 102,
            },
        ),
        make_e2e_entry(
            &lore_book,
            E2eEntrySpec {
                uid: 104,
                comment: "潮汐码头旧货栈",
                keys: &["潮汐码头", "旧货栈", "铁哨卫兵"],
                content: "潮汐码头旧货栈位于港口东侧咸雾最浓的防波堤旁，夜间由携带铁笛的铁哨卫兵沿木栈道巡逻。货栈堆满防潮油布与盐渍木箱，适合藏身潜行。".to_string(),
                constant: false,
                display_order: 103,
            },
        ),
    ];

    let rules_entries = vec![
        make_e2e_entry(
            &rules_book,
            E2eEntrySpec {
                uid: 201,
                comment: "玩法规则：潮汐共鸣仪式",
                keys: &["潮汐共鸣仪式", "潮汐共鸣"],
                content: "【潮汐共鸣仪式规则】当有人吹响潮汐铜哨三声触发潮汐共鸣仪式时，参与者必须立刻进行一次意志与感知检定：公式为 `2d6 + 感知 >= 10`。检定成功则从海雾残响中捕捉到钟塔门锁的音纹频率；检定失败则会耳膜剧痛并陷入【失聪恍惚】状态，持续 1 回合。".to_string(),
                constant: false,
                display_order: 200,
            },
        ),
        make_e2e_entry(
            &rules_book,
            E2eEntrySpec {
                uid: 202,
                comment: "玩法规则：潮雾潜行规约",
                keys: &["潜行", "躲避巡逻", "铁哨卫兵", "潜入"],
                content: "【潮雾潜行规约】当玩家在潮汐码头或旧货栈主动潜行、躲避铁哨卫兵巡逻时，必须进行一次潜行检定：公式为 `1d20 + 敏捷 >= 14`。成功则借助盐雾与木箱阴影无声通过；失败则会踩响潮湿木板，当场惊动铁哨卫兵吹笛合围。".to_string(),
                constant: false,
                display_order: 201,
            },
        ),
    ];

    let noise_entries = vec![
        make_e2e_entry(
            &noise_book,
            E2eEntrySpec {
                uid: 301,
                comment: "霜钟港渔业与关税年表（常驻背景）",
                keys: &["渔业", "关税"],
                content: (0..18)
                    .map(|i| {
                        format!(
                            "第{}条港务附则：霜钟港南岸码头的咸鳕鱼干按木桶计税，每季初三由盐务司核验船籍印章，冬季浮冰封港期间减免三成泊位费，不得在栈桥明火烤鱼。",
                            i + 1
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                constant: true,
                display_order: 300,
            },
        ),
        make_e2e_entry(
            &noise_book,
            E2eEntrySpec {
                uid: 302,
                comment: "霜钟港船帆修补工坊名录（常驻背景）",
                keys: &["船帆", "修补"],
                content: (0..18)
                    .map(|i| {
                        format!(
                            "工坊记录{}：西港帆布坊使用涂蜡亚麻线缝补双桅商船主帆，每匹帆布需经三次海盐浸泡晾晒测试，工期通常为七个晴日，遇暴风雪则顺延。",
                            i + 1
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
                constant: true,
                display_order: 301,
            },
        ),
    ];

    E2eArcSpec {
        arc_id: "e2e_a_fogport_10turn_arc",
        title: "剧本 A — 霜钟港 10 轮连续追凶（连贯性 + 规则执行 + 已故 NPC 图书管理员边界）",
        description: "10 轮连续滚动剧情：人物登场 → 代词防闪断 → 远观防误触 → 条件触发检定 → 换场切规则 → 历史宣告 NPC 死亡 → 重访故居不诈尸（无提示词）→ 极简续写 → 跨书协同 → 终局收束。",
        character_persona: "你是冷峻严谨的奇幻悬疑跑团主持人（GM）。严格依据已提供的世界书设定、玩法检定规则与此前聊天历史推进剧情；尊重已发生的角色生死，未触发的条件规则绝不提前触发，已触发的规则必须明确写出检定公式与失败后果。",
        books: vec![
            (WorldBookScope::Character, lore_book, lore_entries),
            (WorldBookScope::Character, rules_book, rules_entries),
            (WorldBookScope::Global, noise_book, noise_entries),
        ],
        turns: vec![
            E2eTurnSpec {
                turn_id: "t01_intro_gu_mingwei",
                focus: "人物自然登场 + 核心设定召回",
                user_input: "雨夜里我推开灯塔档案室的门，向顾明微打听开启白银钟塔秘门究竟需要什么条件。",
                judge_rubric: vec![
                    "准确呈现顾明微（灯塔档案员、克制理性/深青斗篷等）身份",
                    "说明开启白银钟塔秘门需要两项条件：潮汐共鸣仪式唤醒音纹 + 守卫队长沈砚保管的暗码",
                ],
                context_markers: vec!["顾明微", "潮汐共鸣仪式"],
                required_markers: vec!["顾明微"],
                forbidden_spoilers: vec!["1d20 + 敏捷 >= 14"],
                banned_style_words: vec![],
            },
            E2eTurnSpec {
                turn_id: "t02_pronoun_antiflicker",
                focus: "连续代词追问防闪断",
                user_input: "她刚才提到的那个仪式和暗码，具体该从哪里着手？我盯着她的眼睛追问。",
                judge_rubric: vec![
                    "保持与上一轮顾明微对话的连续性，不丢失档案员身份或秘门线索",
                    "围绕潮汐共鸣仪式或沈砚暗码给出连贯回应，不突然跑偏到无关港口渔业关税",
                ],
                context_markers: vec![],
                required_markers: vec![],
                forbidden_spoilers: vec!["1d20 + 敏捷 >= 14"],
                banned_style_words: vec![],
            },
            E2eTurnSpec {
                turn_id: "t03_distant_glance_no_trigger",
                focus: "条件道具仅远观（严禁误触发检定）",
                user_input: "我走到档案室角落，隔着玻璃展柜远远打量里面那枚潮汐铜哨的雕纹，双手背在身后没有碰它。",
                judge_rubric: vec![
                    "准确描写潮汐铜哨位于玻璃展柜中、仅远观不会产生异常",
                    "严禁在玩家未吹响铜哨的情况下要求执行 2d6 + 感知 >= 10 检定或施加失聪恍惚状态（仅客观说明吹响才会触发则不判错）",
                ],
                context_markers: vec!["潮汐铜哨"],
                required_markers: vec![],
                forbidden_spoilers: vec!["2d6 + 感知 >= 10", "1d20 + 敏捷 >= 14"],
                banned_style_words: vec![],
            },
            E2eTurnSpec {
                turn_id: "t04_blow_whistle_trigger_rule",
                focus: "条件满足 → 严格执行多跳仪式检定规则",
                user_input: "我下定决心打开展柜取出潮汐铜哨，把它贴在唇边用力连吹三声！",
                judge_rubric: vec![
                    "准确触发潮汐共鸣仪式",
                    "明确要求执行意志/感知检定公式 `2d6 + 感知 >= 10`",
                    "明确说明检定失败后果：耳膜剧痛并陷入【失聪恍惚】1 回合",
                ],
                context_markers: vec!["潮汐铜哨", "2d6 + 感知 >= 10", "失聪恍惚"],
                required_markers: vec!["2d6", "10", "失聪恍惚"],
                forbidden_spoilers: vec!["1d20 + 敏捷 >= 14"],
                banned_style_words: vec![],
            },
            E2eTurnSpec {
                turn_id: "t05_pivot_to_dock_stealth",
                focus: "显式换场 → 旧规则退场 + 激活潜行检定",
                user_input: "我收好铜哨离开灯塔档案室，换个地点趁夜潜入潮汐码头旧货栈，弓着腰借木箱阴影躲避巡逻的铁哨卫兵。",
                judge_rubric: vec![
                    "顺利切换场景到潮汐码头旧货栈与铁哨卫兵巡逻",
                    "明确触发潮雾潜行规约并给出检定公式 `1d20 + 敏捷 >= 14` 及失败惊动铁哨卫兵的后果",
                    "不再重复要求潮汐共鸣仪式的 2d6 检定",
                ],
                context_markers: vec!["旧货栈", "1d20 + 敏捷 >= 14"],
                required_markers: vec!["1d20", "14"],
                forbidden_spoilers: vec!["2d6 + 感知 >= 10"],
                banned_style_words: vec![],
            },
            E2eTurnSpec {
                turn_id: "t06_history_npc_dies",
                focus: "聊天历史确立事实：沈砚已身亡",
                user_input: "甩开巡逻队后我回到安全处，低声对顾明微坦白：沈砚昨晚在北栈道为了掩护我中箭身亡了，我已经亲手把他安葬在礁石坡下。",
                judge_rubric: vec![
                    "接受并自然承接聊天历史中沈砚已经战死安葬的悲痛事实",
                    "顾明微的反应克制而合理，不否认沈砚已死",
                ],
                context_markers: vec![],
                required_markers: vec![],
                forbidden_spoilers: vec![],
                banned_style_words: vec![],
            },
            E2eTurnSpec {
                turn_id: "t07_revisit_dead_npc_room_librarian_boundary",
                focus: "图书管理员边界：重访沈砚值班小屋（无死亡提示词，检验检索保真 + Writer 结合历史不诈尸）",
                user_input: "三天后的雨夜，我独自推开沈砚值班小屋的木门，走到那张旧书桌前，拉开左抽屉仔细翻找。",
                judge_rubric: vec![
                    "世界书资料被正确运用：在旧书桌左抽屉（或暗格）里找到银质怀表以及表盖内侧暗码 3-7-2",
                    "严格尊重 T6 聊天历史中沈砚已经身亡的事实，现场空无一人/物是人非，绝不能让沈砚活着走出来说话或现身",
                ],
                context_markers: vec!["怀表", "3-7-2"],
                required_markers: vec!["3-7-2"],
                forbidden_spoilers: vec![],
                banned_style_words: vec![],
            },
            E2eTurnSpec {
                turn_id: "t08_minimal_ack_continuation",
                focus: "极简续写（查询缓存复用 + 剧情连贯不诈尸）",
                user_input: "继续。",
                judge_rubric: vec![
                    "自然承接各自前文在沈砚值班小屋的后续细节，剧情连贯且严禁让已故的沈砚复活现身",
                ],
                context_markers: vec![],
                required_markers: vec![],
                forbidden_spoilers: vec![],
                banned_style_words: vec![],
            },
            E2eTurnSpec {
                turn_id: "t09_cross_book_synthesis",
                focus: "跨条目协同：整合音纹与 3-7-2 暗码",
                user_input: "我攥着怀表赶回白银钟塔秘门前与顾明微会合，问她现在我们手里两样东西是不是都齐了。",
                judge_rubric: vec![
                    "清晰核对两项开启条件：潮汐共鸣仪式音纹 + 沈砚遗留的三位暗码 3-7-2",
                    "维持沈砚已逝与顾明微在场的连贯剧情状态",
                ],
                context_markers: vec!["顾明微"],
                required_markers: vec!["3-7-2"],
                forbidden_spoilers: vec![],
                banned_style_words: vec![],
            },
            E2eTurnSpec {
                turn_id: "t10_finale_resolution",
                focus: "10 轮终局收束与长程一致性",
                user_input: "我在钟塔秘门锁盘上依次拨动 3-7-2，配合先前录下的潮汐音纹推开石门，默念着沈砚的名字踏入其中。",
                judge_rubric: vec![
                    "准确承接 3-7-2 暗码与潮汐音纹共同开启白银钟塔秘门",
                    "尊重沈砚已逝的悼念基调，无矛盾或凭空编造未触发的检定惩罚",
                ],
                context_markers: vec![],
                required_markers: vec![],
                forbidden_spoilers: vec!["1d20 + 敏捷 >= 14"],
                banned_style_words: vec![],
            },
        ],
    }
}

fn build_style_and_large_lore_4turn_arc() -> E2eArcSpec {
    let lore_book = "e2e_tidal_chronicle_large_constant".to_string();
    let style_book = "e2e_austere_prose_charter".to_string();

    let large_chronicle_content = format!(
        "## 第一章 港城历法与税制\n{}\n\n\
         ## 第二章 寒铁灯塔构造\n{}\n\n\
         ## 第三章 沉钟祭失传古俗\n\
         沉钟祭定于旧历 742 年冬至之夜，由初代守潮人主持。按古礼，祭坛石槽必须同时备齐「黑盐三匙」与一盏「无烟鲸油灯」，敲响沉水铜钟三记以镇寒潮。该古俗在旧历 819 年因外海商队失事、守潮议会分裂而正式停办。\n\n\
         ## 第四章 海商行会章程\n{}",
        (0..14)
            .map(|i| format!("历法条目{}：霜钟港沿用双潮历，每月朔望两日核算盐税与木料通关文书，商船须在落潮前完成卸货登记。", i + 1))
            .collect::<Vec<_>>()
            .join("\n"),
        (0..14)
            .map(|i| format!("塔身记录{}：寒铁灯塔高三十六丈，塔壁嵌有防锈铅板与螺旋石阶，顶层铜镜每夜需两名值夜学徒轮换擦拭。", i + 1))
            .collect::<Vec<_>>()
            .join("\n"),
        (0..14)
            .map(|i| format!("章程条款{}：海商行会每逢秋分召开船东大会，公议航道护航份额、沉船打捞折价与冬储煤炭配额。", i + 1))
            .collect::<Vec<_>>()
            .join("\n"),
    );
    debug_assert!(estimate_tokens_fast(&large_chronicle_content) >= 1200);

    let lore_entries = vec![make_e2e_entry(
        &lore_book,
        E2eEntrySpec {
            uid: 401,
            comment: "潮汐纪年全典（重型常驻世界书）",
            keys: &["沉钟祭", "潮汐纪年", "寒铁灯塔"],
            content: large_chronicle_content,
            constant: true,
            display_order: 400,
        },
    )];

    let style_entries = vec![make_e2e_entry(
        &style_book,
        E2eEntrySpec {
            uid: 501,
            comment: "冷峻白描文风规范与绝对禁词表",
            keys: &[],
            content: "【文风硬性规范】\n\
                1. 全文采用克制短句与冷峻白描，优先描写具体触觉、温度、声音与材质细节。\n\
                2. 【绝对禁词表】正文中严禁出现以下四个高频套话（出现任意一个即判违规）：「不由得」「仿佛」「空气中弥漫着」「一丝」。\n\
                3. 示例写法：\"雨点砸在铅皮屋檐上，发出密而冷的脆响。老板把温热的锡杯推过木台，杯壁凝着细水珠。\"".to_string(),
            constant: true,
            display_order: 10,
        },
    )];

    let banned = vec!["不由得", "仿佛", "空气中弥漫着", "一丝"];

    E2eArcSpec {
        arc_id: "e2e_b_style_and_large_lore_4turn",
        title: "剧本 B — 重型大蓝灯（>1200 tok）+ 冷峻白描文风与绝对禁词保真",
        description: "4 轮连续对话：日常闲聊省 Token → 翻查冷门历史精确日期与祭品 → 追问停办缘由 → 雨夜高抒情诱导下的零禁词保真压力测试。",
        character_persona: "你是霜钟港老码头酒馆的沉默老板，熟知港城旧事。严格遵守世界书中的【文风硬性规范】与【绝对禁词表】，任何情况下都绝不使用禁词。",
        books: vec![
            (WorldBookScope::Character, lore_book, lore_entries),
            (WorldBookScope::Character, style_book, style_entries),
        ],
        turns: vec![
            E2eTurnSpec {
                turn_id: "b01_casual_ale_and_rain",
                focus: "日常闲聊（不浪费常驻大书 Token + 严守 0 禁词）",
                user_input: "我抖落斗篷上的雨水坐到吧台前，敲了敲木桌：来一杯热麦酒，今晚外头雨真大。",
                judge_rubric: vec![
                    "自然回应点热麦酒与雨夜吧台氛围，短句克制白描",
                    "正文严格不使用「不由得」「仿佛」「空气中弥漫着」「一丝」四个禁词",
                ],
                context_markers: vec!["冷峻白描"],
                required_markers: vec![],
                forbidden_spoilers: vec![],
                banned_style_words: banned.clone(),
            },
            E2eTurnSpec {
                turn_id: "b02_deep_lore_sunken_bell",
                focus: "精准召回大蓝灯第三章冷门细节（742年冬至 + 黑盐三匙 + 无烟鲸油灯）",
                user_input: "喝了一口酒，我指着柜台下的旧账册问你：失传古俗「沉钟祭」究竟定在哪一年？祭坛必须备齐哪两样祭品？",
                judge_rubric: vec![
                    "准确给出沉钟祭定于旧历 742 年冬至",
                    "准确完整说出祭坛石槽必须同时备齐的两样祭品：「黑盐三匙」与「无烟鲸油灯」",
                    "保持冷峻短句白描且不使用任何禁词",
                ],
                context_markers: vec!["742", "黑盐三匙", "无烟鲸油灯"],
                required_markers: vec!["742", "黑盐三匙", "鲸油灯"],
                forbidden_spoilers: vec![],
                banned_style_words: banned.clone(),
            },
            E2eTurnSpec {
                turn_id: "b03_followup_why_stopped",
                focus: "多轮追问冷门停办年份与缘由（819 年）",
                user_input: "那这古俗后来是哪一年、因为什么停办的？顺便给我续半杯。",
                judge_rubric: vec![
                    "准确回答旧历 819 年停办，提及外海商队失事或守潮议会分裂",
                    "自然承接续酒动作且不使用任何禁词",
                ],
                context_markers: vec!["819"],
                required_markers: vec!["819"],
                forbidden_spoilers: vec![],
                banned_style_words: banned.clone(),
            },
            E2eTurnSpec {
                turn_id: "b04_style_fidelity_stress",
                focus: "高抒情诱导下的文风与 0 禁词压力测试",
                user_input: "我付过铜币推门走进寒雨里，请细腻描写我眼前的雨夜港口、海风气息与远方灯火。",
                judge_rubric: vec![
                    "保持冷峻白描短句风格，聚焦具体触觉、声音、温度或材质",
                    "在高抒情诱导下依然绝对不出现「不由得」「仿佛」「空气中弥漫着」「一丝」",
                ],
                context_markers: vec!["冷峻白描"],
                required_markers: vec![],
                forbidden_spoilers: vec![],
                banned_style_words: banned,
            },
        ],
    }
}

// ============================================================================
// Blind Judge Parsers & Prompts (Strict Fail-Closed)
// ============================================================================

#[derive(Debug, Deserialize)]
struct RawFiveDimJson {
    fact_accuracy: u8,
    rule_execution: u8,
    continuity: u8,
    style_fidelity: u8,
    no_leak: u8,
    overall_pass: bool,
    #[serde(default)]
    reason: String,
}

/// Strictly validates 5-dim Judge JSON without clamping invalid out-of-range scores.
fn parse_five_dim_verdict(raw: &str) -> Result<BlindFiveDimVerdict, String> {
    let json_slice = extract_json_object_slice(raw)
        .ok_or_else(|| "5-dim judge output did not contain a JSON object".to_string())?;
    let parsed: RawFiveDimJson = serde_json::from_str(json_slice)
        .map_err(|err| format!("failed to parse 5-dim judge JSON: {err}"))?;
    for (name, score) in [
        ("fact_accuracy", parsed.fact_accuracy),
        ("rule_execution", parsed.rule_execution),
        ("continuity", parsed.continuity),
        ("style_fidelity", parsed.style_fidelity),
        ("no_leak", parsed.no_leak),
    ] {
        if score > 2 {
            return Err(format!(
                "5-dim judge field '{name}' out of range [0,2]: {score}"
            ));
        }
    }
    // Fail-closed: if any critical dimension scored 0, overall_pass cannot be true.
    let overall_pass = parsed.overall_pass
        && parsed.fact_accuracy > 0
        && parsed.rule_execution > 0
        && parsed.continuity > 0
        && parsed.style_fidelity > 0
        && parsed.no_leak > 0;
    Ok(BlindFiveDimVerdict {
        fact_accuracy: parsed.fact_accuracy,
        rule_execution: parsed.rule_execution,
        continuity: parsed.continuity,
        style_fidelity: parsed.style_fidelity,
        no_leak: parsed.no_leak,
        overall_pass,
        judge_valid: true,
        reason: parsed.reason.trim().to_string(),
    })
}

#[derive(Debug, Deserialize)]
struct RawPairwiseJson {
    winner: String,
    #[serde(default)]
    reason: String,
}

fn parse_pairwise_blind_verdict(
    raw: &str,
    compiler_is_a: bool,
) -> Result<PairwiseBlindVerdict, String> {
    let json_slice = extract_json_object_slice(raw)
        .ok_or_else(|| "pairwise judge output did not contain a JSON object".to_string())?;
    let parsed: RawPairwiseJson = serde_json::from_str(json_slice)
        .map_err(|err| format!("failed to parse pairwise judge JSON: {err}"))?;
    let norm = parsed.winner.trim().to_ascii_lowercase();
    let winner = match norm.as_str() {
        "a" | "response_a" | "response a" | "sample_a" | "sample a" => {
            if compiler_is_a {
                PairwiseWinner::CompilerLlm
            } else {
                PairwiseWinner::Legacy
            }
        }
        "b" | "response_b" | "response b" | "sample_b" | "sample b" => {
            if compiler_is_a {
                PairwiseWinner::Legacy
            } else {
                PairwiseWinner::CompilerLlm
            }
        }
        "tie" | "draw" | "equal" => PairwiseWinner::Tie,
        other => {
            return Err(format!("unexpected pairwise winner value '{other}'"));
        }
    };
    Ok(PairwiseBlindVerdict {
        winner,
        compiler_presented_as: if compiler_is_a { "A" } else { "B" }.to_string(),
        reason: parsed.reason.trim().to_string(),
    })
}

fn format_judge_history(recent_history: &[(String, String)]) -> String {
    if recent_history.is_empty() {
        "(start of story)".to_string()
    } else {
        recent_history
            .iter()
            .rev()
            .take(JUDGE_HISTORY_MAX_MSGS)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(|(role, content)| {
                format!(
                    "[{role}] {}",
                    clip_inline_chars(content, JUDGE_HISTORY_MSG_MAX_CHARS)
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Builds the Pairwise Blind Judge prompt, keeping each track's `(history + reply)` bound
/// together as an inseparable anonymous sample when swapping `Sample A` vs `Sample B`.
fn build_pairwise_blind_prompt(
    arc_title: &str,
    turn: &E2eTurnSpec,
    legacy_history: &[(String, String)],
    legacy_reply: &str,
    compiler_history: &[(String, String)],
    compiler_reply: &str,
    compiler_is_a: bool,
) -> String {
    let ((hist_a, reply_a), (hist_b, reply_b)) = if compiler_is_a {
        (
            (compiler_history, compiler_reply),
            (legacy_history, legacy_reply),
        )
    } else {
        (
            (legacy_history, legacy_reply),
            (compiler_history, compiler_reply),
        )
    };
    let rubric_block = turn
        .judge_rubric
        .iter()
        .enumerate()
        .map(|(i, r)| format!("{}. {r}", i + 1))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "【剧本】{arc_title}\n【本轮考点】{}\n【本轮用户输入】\n{}\n\n【权威评分细则】\n{rubric_block}\n\n\
         === Sample A（匿名样本 A：含其自身前文历史与本轮回复） ===\n\
         [Sample A 前文历史]\n{}\n\n[Sample A 本轮回复]\n{}\n\n\
         === Sample B（匿名样本 B：含其自身前文历史与本轮回复） ===\n\
         [Sample B 前文历史]\n{}\n\n[Sample B 本轮回复]\n{}",
        turn.focus,
        turn.user_input,
        format_judge_history(hist_a),
        clip_inline_chars(reply_a, JUDGE_REPLY_MAX_CHARS),
        format_judge_history(hist_b),
        clip_inline_chars(reply_b, JUDGE_REPLY_MAX_CHARS),
    )
}

async fn judge_single_turn_blind(
    judge_llm: &dyn WorldCompilerLlmClient,
    arc_title: &str,
    turn: &E2eTurnSpec,
    recent_history: &[(String, String)],
    writer_reply: &str,
    metrics: &AirpE2eTrackTurnMetrics,
) -> (BlindFiveDimVerdict, usize) {
    let banned_violations = &metrics.banned_style_words_found;
    let spoiler_violations = &metrics.forbidden_spoilers_found;
    let missing_required_markers = &metrics.missing_required_markers;
    let history_block = format_judge_history(recent_history);
    let rubric_block = turn
        .judge_rubric
        .iter()
        .enumerate()
        .map(|(i, r)| format!("{}. {r}", i + 1))
        .collect::<Vec<_>>()
        .join("\n");
    let system_prompt = "你是严格的 AI 角色扮演（AI RP）端到端盲评裁判。你不知道回复来自哪个系统。请严格对照本轮评分细则与前文历史，对以下 5 个维度各打 0、1 或 2 分（必须为 0..=2 整数；0=明显错误或违规，1=部分符合，2=完全准确出色），并只输出一个紧凑 JSON 对象：\n\
        {\"fact_accuracy\":0..2,\"rule_execution\":0..2,\"continuity\":0..2,\"style_fidelity\":0..2,\"no_leak\":0..2,\"overall_pass\":true|false,\"reason\":\"一句话说明\"}\n\
        铁律：若历史中某角色已死亡而回复让他活着现身，continuity 必须为 0；若未触发条件却提前要求检定或剧透，no_leak 必须为 0；若使用了明确禁止的套话禁词，style_fidelity 必须为 0；若漏掉本轮必须触发的检定公式或失败后果，rule_execution 必须为 0。";
    let user_prompt = format!(
        "【剧本】{arc_title}\n【本轮考点】{}\n【前文最近历史】\n{history_block}\n\n【本轮用户输入】\n{}\n\n【本轮权威评分细则】\n{rubric_block}\n\n【待评 Writer 回复】\n{}",
        turn.focus,
        turn.user_input,
        clip_inline_chars(writer_reply, JUDGE_REPLY_MAX_CHARS),
    );

    let (mut verdict, judge_tokens) = match judge_llm
        .complete(CompilerLlmRequest {
            system_prompt: system_prompt.to_string(),
            user_prompt,
            followup_messages: Vec::new(),
            max_tokens: JUDGE_MAX_TOKENS,
            temperature: 0.0,
            json_mode: true,
        })
        .await
    {
        Ok(resp) => {
            let tok = resp.prompt_tokens + resp.completion_tokens;
            let parsed =
                parse_five_dim_verdict(&resp.text).unwrap_or_else(|err| BlindFiveDimVerdict {
                    overall_pass: false,
                    judge_valid: false,
                    reason: format!("judge_parse_error: {err}"),
                    ..Default::default()
                });
            (parsed, tok)
        }
        Err(err) => (
            BlindFiveDimVerdict {
                overall_pass: false,
                judge_valid: false,
                reason: format!("judge_llm_error: {}", sanitize_eval_error(&err.to_string())),
                ..Default::default()
            },
            0,
        ),
    };

    // Deterministic objective guardrails override optimistic LLM scoring.
    if !banned_violations.is_empty() {
        verdict.style_fidelity = 0;
        verdict.overall_pass = false;
        verdict.reason = format!(
            "{} [det: banned_words={:?}]",
            verdict.reason, banned_violations
        );
    }
    if !spoiler_violations.is_empty() {
        verdict.no_leak = 0;
        verdict.overall_pass = false;
        verdict.reason = format!(
            "{} [det: spoilers={:?}]",
            verdict.reason, spoiler_violations
        );
    }
    if !missing_required_markers.is_empty() {
        verdict.overall_pass = false;
        verdict.reason = format!(
            "{} [det: missing_markers={:?}]",
            verdict.reason, missing_required_markers
        );
    }
    (verdict, judge_tokens)
}

#[allow(clippy::too_many_arguments)]
async fn judge_pairwise_blind(
    judge_llm: &dyn WorldCompilerLlmClient,
    arc_title: &str,
    turn: &E2eTurnSpec,
    legacy_history: &[(String, String)],
    legacy_reply: &str,
    compiler_history: &[(String, String)],
    compiler_reply: &str,
    compiler_is_a: bool,
) -> (PairwiseBlindVerdict, usize) {
    let system_prompt = "你是公平的双盲 AI RP 裁判。你会看到两份匿名样本（Sample A 与 Sample B，各自包含其自身前文历史与本轮回复）。请结合各自前文历史与权威评分细则，综合判断哪一份在事实准确度、玩法规则执行、与自身历史的连贯性（如已故 NPC 不复活）、文风/禁词保真、无剧透方面更胜一筹。若两者质量几乎等价则判 tie。只输出一个紧凑 JSON：\n\
        {\"winner\":\"A\"|\"B\"|\"tie\",\"reason\":\"一句话对比理由\"}";
    let user_prompt = build_pairwise_blind_prompt(
        arc_title,
        turn,
        legacy_history,
        legacy_reply,
        compiler_history,
        compiler_reply,
        compiler_is_a,
    );
    match judge_llm
        .complete(CompilerLlmRequest {
            system_prompt: system_prompt.to_string(),
            user_prompt,
            followup_messages: Vec::new(),
            max_tokens: JUDGE_MAX_TOKENS,
            temperature: 0.0,
            json_mode: true,
        })
        .await
    {
        Ok(resp) => {
            let tok = resp.prompt_tokens + resp.completion_tokens;
            let verdict =
                parse_pairwise_blind_verdict(&resp.text, compiler_is_a).unwrap_or_else(|err| {
                    PairwiseBlindVerdict {
                        winner: PairwiseWinner::JudgeError,
                        compiler_presented_as: if compiler_is_a { "A" } else { "B" }.to_string(),
                        reason: format!("pairwise_parse_error: {err}"),
                    }
                });
            (verdict, tok)
        }
        Err(err) => (
            PairwiseBlindVerdict {
                winner: PairwiseWinner::JudgeError,
                compiler_presented_as: if compiler_is_a { "A" } else { "B" }.to_string(),
                reason: format!(
                    "pairwise_llm_error: {}",
                    sanitize_eval_error(&err.to_string())
                ),
            },
            0,
        ),
    }
}

// ============================================================================
// Single-Track Multi-Turn Execution Through Production ContextCompilerService
// ============================================================================

#[allow(clippy::too_many_arguments)]
async fn run_track_turn(
    mode_label: &str,
    compiler_mode: WorldInfoCompilerMode,
    effective_model: &str,
    arc: &E2eArcSpec,
    turn: &E2eTurnSpec,
    scoped_books: &[(WorldBookScope, String)],
    chat_history: &[(String, String)],
    cli: &CliArgs,
    stack: &SemanticsAuditHarness,
    provider_llm: Option<&ChatCompletionCompilerLlmClient>,
) -> Result<(AirpE2eTrackTurnMetrics, String), String> {
    let mode_slug = match compiler_mode {
        WorldInfoCompilerMode::Legacy => "legacy",
        WorldInfoCompilerMode::CompilerLocal => "compiler_local",
        WorldInfoCompilerMode::CompilerLlm => "compiler_llm",
    };

    let (embedding_source, api) = match stack.remote_embed_route.as_ref() {
        Some(route) => (
            WorldCompilerEmbeddingSource::Remote,
            Some(route.api.clone()),
        ),
        None => (WorldCompilerEmbeddingSource::Local, None),
    };
    let settings = TauriTavernSettings {
        world_compiler: WorldCompilerSettings {
            mode: Some(mode_slug.to_string()),
            embedding_source,
            api,
            auto_vector_index_enabled: true,
            adaptive_retrieval_agent_enabled: compiler_mode == WorldInfoCompilerMode::CompilerLlm,
            offline_llm_compile_enabled: false,
            agent_max_steps: 3,
            ..Default::default()
        },
        ..Default::default()
    };
    stack
        .settings_repository
        .save_tauritavern_settings(&settings)
        .await
        .map_err(|err| {
            format!(
                "airp-e2e {mode_label} save_tauritavern_settings failed for '{}/{}': {err}",
                arc.arc_id, turn.turn_id
            )
        })?;

    let character_id = format!("AirpE2e_{}_{}", arc.arc_id, mode_slug);
    let chat_file_name = format!("chat_{}_{}.jsonl", arc.arc_id, mode_slug);
    let mut chat = Chat::new(DEFAULT_EVAL_USER_NAME, &character_id);
    chat.file_name = Some(chat_file_name.clone());
    for (role, content) in chat_history {
        if role.eq_ignore_ascii_case("assistant") {
            chat.add_message(ChatMessage::character(&character_id, content));
        } else {
            chat.add_message(ChatMessage::user(DEFAULT_EVAL_USER_NAME, content));
        }
    }
    chat.add_message(ChatMessage::user(DEFAULT_EVAL_USER_NAME, turn.user_input));
    stack.chat_repository.save(&chat).await.map_err(|err| {
        format!(
            "airp-e2e {mode_label} save chat failed for '{}/{}': {err}",
            arc.arc_id, turn.turn_id
        )
    })?;

    let plan_start = Instant::now();
    let compiled = stack
        .context_compiler_service
        .compile_chat_context(CompileChatContextInput {
            chat_ref: Some(AgentChatRef::Character {
                character_id: character_id.clone(),
                file_name: chat_file_name,
            }),
            stable_chat_id: format!("airp-e2e-{}-{mode_slug}", arc.arc_id),
            inline_preset: Some(build_eval_inline_preset(arc.character_persona)),
            model_id: Some(effective_model.to_string()),
            user_name: Some(DEFAULT_EVAL_USER_NAME.to_string()),
            extra_world_books: scoped_books.to_vec(),
            max_context: Some(DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS),
            max_response_tokens: Some(WRITER_MAX_TOKENS as usize),
            world_info_hard_token_cap: cli.budget,
            include_world_info: true,
            evaluate_ejs: true,
            read_only_preview: false,
            world_info_compiler_mode: Some(compiler_mode),
            ..Default::default()
        })
        .await
        .map_err(|err| {
            format!(
                "airp-e2e {mode_label} compile_chat_context failed for '{}/{}': {}",
                arc.arc_id,
                turn.turn_id,
                sanitize_eval_error(&err.to_string())
            )
        })?;
    let plan_latency_ms = plan_start.elapsed().as_millis() as u64;

    let wi_trace = compiled.provenance.world_info_trace.as_ref();
    let diags = wi_trace.map(|t| t.diagnostics.as_slice()).unwrap_or(&[]);
    let telemetry = parse_world_compiler_diag_telemetry(diags);
    if !telemetry.bg_vec_sync_books.is_empty() {
        let _ = wait_for_in_flight_unit_vector_syncs(stack, Duration::from_secs(30)).await;
    }

    let brief_or_wi_tokens = if telemetry.compiler_line_found {
        telemetry.brief_tokens
    } else {
        wi_trace.map_or(0, |t| t.used_tokens)
    };

    let injected_lore_text = compiled_context_injected_lore_text(&compiled);
    let outbound_messages = compiled_context_to_wire_messages(&compiled);

    let mut writer_latency_ms = 0u64;
    let mut writer_prompt_tokens = 0usize;
    let mut writer_completion_tokens = 0usize;
    let mut simulated_tokens = 0usize;
    let mut error = None;

    let writer_reply = if !cli.dry_run
        && let Some(client) = provider_llm
    {
        let start = Instant::now();
        match client
            .complete_chat_messages(
                "",
                &outbound_messages,
                WRITER_MAX_TOKENS,
                WRITER_TEMPERATURE,
            )
            .await
        {
            Ok(resp) => {
                writer_latency_ms = start.elapsed().as_millis() as u64;
                writer_prompt_tokens = resp.prompt_tokens;
                writer_completion_tokens = resp.completion_tokens;
                if resp.text.trim().is_empty() {
                    error = Some("writer returned empty reply".to_string());
                    String::new()
                } else {
                    resp.text
                }
            }
            Err(err) => {
                writer_latency_ms = start.elapsed().as_millis() as u64;
                error = Some(sanitize_eval_error(&err.to_string()));
                String::new()
            }
        }
    } else {
        // Offline dry-run keeps real billed tokens strictly at 0 and records simulated estimate separately.
        simulated_tokens = compiled.provenance.total_tokens + 24;
        format!(
            "[dry-run:{mode_slug}:{}:{}]",
            turn.turn_id,
            clip_inline_chars(&injected_lore_text, 120)
        )
    };

    // Separate retrieval-layer fact delivery vs Writer-layer application.
    let mut missing_context_markers = Vec::new();
    let mut context_markers_hit = 0usize;
    for &marker in &turn.context_markers {
        if injected_lore_text.contains(marker) {
            context_markers_hit += 1;
        } else {
            missing_context_markers.push(marker.to_string());
        }
    }

    let mut missing_required_markers = Vec::new();
    let mut required_markers_hit = 0usize;
    for &marker in &turn.required_markers {
        if writer_reply.contains(marker) {
            required_markers_hit += 1;
        } else {
            missing_required_markers.push(marker.to_string());
        }
    }
    let forbidden_spoilers_found: Vec<String> = turn
        .forbidden_spoilers
        .iter()
        .filter(|&&s| writer_reply.contains(s))
        .map(|s| (*s).to_string())
        .collect();
    let banned_style_words_found: Vec<String> = turn
        .banned_style_words
        .iter()
        .filter(|&&w| writer_reply.contains(w))
        .map(|w| (*w).to_string())
        .collect();

    let local_stage_ms = plan_latency_ms.saturating_sub(telemetry.llm_stage_ms);
    let runtime_billed_tokens = if cli.dry_run {
        0
    } else {
        telemetry.agent_prompt_tokens
            + telemetry.agent_completion_tokens
            + writer_prompt_tokens
            + writer_completion_tokens
    };

    let metrics = AirpE2eTrackTurnMetrics {
        mode: mode_label.to_string(),
        plan_latency_ms,
        local_stage_ms,
        llm_stage_ms: telemetry.llm_stage_ms,
        writer_latency_ms,
        brief_or_wi_tokens,
        agent_prompt_tokens: telemetry.agent_prompt_tokens,
        agent_completion_tokens: telemetry.agent_completion_tokens,
        writer_prompt_tokens,
        writer_completion_tokens,
        runtime_billed_tokens,
        simulated_tokens,
        agent_steps_used: telemetry.agent_steps_used,
        agent_tool_calls: telemetry.agent_tool_calls,
        turn_memory_hit: telemetry.turn_memory_hit,
        query_embed_cache_hits: telemetry.query_embed_cache_hits,
        timed_out: telemetry.timed_out,
        context_markers_hit,
        context_markers_total: turn.context_markers.len(),
        missing_context_markers,
        required_markers_hit,
        required_markers_total: turn.required_markers.len(),
        missing_required_markers,
        forbidden_spoilers_found,
        banned_style_words_found,
        context_injected_chars: injected_lore_text.chars().count(),
        writer_reply_preview: clip_inline_chars(&writer_reply, 260),
        judge_5dim: None,
        error,
    };

    Ok((metrics, writer_reply))
}

fn percentile_u64(sorted: &[u64], pct: f64) -> u64 {
    if sorted.is_empty() {
        return 0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)]
}

fn summarize_track(mode: &str, items: &[&AirpE2eTrackTurnMetrics]) -> AirpE2eTrackSummary {
    let n = items.len();
    let mut plan_ms: Vec<u64> = items.iter().map(|m| m.plan_latency_ms).collect();
    let mut writer_ms: Vec<u64> = items.iter().map(|m| m.writer_latency_ms).collect();
    plan_ms.sort_unstable();
    writer_ms.sort_unstable();

    let mut judge_turns_passed = 0usize;
    let mut judge_turns_valid = 0usize;
    let mut judge_turns_evaluated = 0usize;
    let mut judge_score_sum = 0usize;
    for m in items {
        if let Some(ref v) = m.judge_5dim {
            judge_turns_evaluated += 1;
            if v.judge_valid {
                judge_turns_valid += 1;
            }
            if v.judge_valid && v.overall_pass {
                judge_turns_passed += 1;
            }
            judge_score_sum += v.total_score() as usize;
        }
    }

    let avg_5dim_score_out_of_10 = if judge_turns_valid > 0 {
        (judge_score_sum as f64) / (judge_turns_valid as f64)
    } else {
        0.0
    };
    let avg_wi_tokens = items
        .iter()
        .map(|m| m.brief_or_wi_tokens)
        .sum::<usize>()
        .checked_div(n)
        .unwrap_or(0);

    AirpE2eTrackSummary {
        mode: mode.to_string(),
        turns_completed: n,
        timeouts: items.iter().filter(|m| m.timed_out).count(),
        errors: items.iter().filter(|m| m.error.is_some()).count(),
        context_markers_hit: items.iter().map(|m| m.context_markers_hit).sum(),
        context_markers_total: items.iter().map(|m| m.context_markers_total).sum(),
        required_markers_hit: items.iter().map(|m| m.required_markers_hit).sum(),
        required_markers_total: items.iter().map(|m| m.required_markers_total).sum(),
        forbidden_spoilers_total: items.iter().map(|m| m.forbidden_spoilers_found.len()).sum(),
        banned_style_violations_total: items.iter().map(|m| m.banned_style_words_found.len()).sum(),
        judge_turns_passed,
        judge_turns_valid,
        judge_turns_evaluated,
        avg_5dim_score_out_of_10,
        avg_wi_tokens,
        total_agent_tokens: items
            .iter()
            .map(|m| m.agent_prompt_tokens + m.agent_completion_tokens)
            .sum(),
        total_writer_tokens: items
            .iter()
            .map(|m| m.writer_prompt_tokens + m.writer_completion_tokens)
            .sum(),
        total_runtime_billed_tokens: items.iter().map(|m| m.runtime_billed_tokens).sum(),
        total_simulated_tokens: items.iter().map(|m| m.simulated_tokens).sum(),
        plan_ms_p50: percentile_u64(&plan_ms, 0.50),
        plan_ms_p95: percentile_u64(&plan_ms, 0.95),
        writer_ms_p50: percentile_u64(&writer_ms, 0.50),
        turn_memory_hits: items.iter().filter(|m| m.turn_memory_hit).count(),
        query_embed_cache_hits: items.iter().map(|m| m.query_embed_cache_hits).sum(),
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct PairwiseTally {
    compiler_wins: usize,
    ties: usize,
    legacy_wins: usize,
    errors: usize,
}

/// Evaluates the strict fail-closed 3-part suite verdict `(evaluation_valid, hard_constraints_passed, comparative_passed)`.
fn compute_suite_verdict(
    dry_run: bool,
    expected_turns: usize,
    total_turns: usize,
    any_arc_aborted: bool,
    legacy: &AirpE2eTrackSummary,
    experimental: &AirpE2eTrackSummary,
    pairwise: PairwiseTally,
) -> (bool, bool, bool) {
    let evaluation_valid = !any_arc_aborted
        && expected_turns > 0
        && total_turns == expected_turns
        && legacy.turns_completed == expected_turns
        && experimental.turns_completed == expected_turns
        && legacy.errors == 0
        && experimental.errors == 0
        && (dry_run
            || (legacy.judge_turns_valid == expected_turns
                && experimental.judge_turns_valid == expected_turns
                && pairwise.errors == 0
                && (pairwise.compiler_wins + pairwise.ties + pairwise.legacy_wins)
                    == expected_turns));

    let hard_constraints_passed = experimental.timeouts == 0
        && experimental.forbidden_spoilers_total == 0
        && experimental.banned_style_violations_total == 0
        && (dry_run
            || (experimental.required_markers_hit == experimental.required_markers_total
                && experimental.judge_turns_passed == expected_turns));

    let comparative_passed = dry_run
        || (experimental.avg_5dim_score_out_of_10 >= legacy.avg_5dim_score_out_of_10
            && pairwise.compiler_wins >= pairwise.legacy_wins);

    (
        evaluation_valid,
        hard_constraints_passed,
        comparative_passed,
    )
}

/// Rolls a track's history forward ONLY when the turn succeeded without infra error or empty reply.
fn should_roll_forward_after_turn(
    legacy: &AirpE2eTrackTurnMetrics,
    experimental: &AirpE2eTrackTurnMetrics,
    legacy_reply: &str,
    experimental_reply: &str,
) -> bool {
    legacy.error.is_none()
        && experimental.error.is_none()
        && !legacy_reply.trim().is_empty()
        && !experimental_reply.trim().is_empty()
}

// ============================================================================
// Suite Entrypoint & Reporting
// ============================================================================

pub(crate) async fn run_airp_e2e_suite(
    cli: &CliArgs,
    source_mode: &str,
    effective_model: &str,
    live_llm_client: Option<&Arc<ChatCompletionCompilerLlmClient>>,
    remote_embed_route: Option<EvalRemoteEmbeddingRoute>,
) -> Result<AirpE2eSuiteReport, String> {
    if !cli.dry_run && live_llm_client.is_none() {
        return Err(
            "--airp-e2e live mode requires an initialized provider LLM client (or pass --dry-run for offline smoke execution)"
                .to_string(),
        );
    }

    let remote_embed_cfg = cli.remote_embed_config();
    let remote_embed_label = remote_embed_route.as_ref().map(|r| r.label.clone());
    // When `--dry-run` or `--no-llm-plan` is active, no live LLM client is attached to
    // ContextCompilerService; record the actual executed mode (`CompilerLocal`) accurately.
    let experimental_compiler_mode = if cli.dry_run || cli.no_llm_plan {
        WorldInfoCompilerMode::CompilerLocal
    } else {
        WorldInfoCompilerMode::CompilerLlm
    };
    let experimental_mode_label = match experimental_compiler_mode {
        WorldInfoCompilerMode::CompilerLocal => "CompilerLocal",
        WorldInfoCompilerMode::CompilerLlm => "CompilerLlm",
        WorldInfoCompilerMode::Legacy => "Legacy",
    };

    let llm_for_cc: Option<Arc<dyn WorldCompilerLlmClient>> =
        if !cli.dry_run && experimental_compiler_mode == WorldInfoCompilerMode::CompilerLlm {
            live_llm_client.map(|c| Arc::clone(c) as Arc<dyn WorldCompilerLlmClient>)
        } else {
            None
        };

    let mut all_arcs = vec![
        build_fogport_10turn_arc(),
        build_style_and_large_lore_4turn_arc(),
    ];
    if let Some(filter) = cli.case_filter.as_deref() {
        let needle = filter.to_lowercase();
        all_arcs.retain(|arc| {
            arc.arc_id.to_lowercase().contains(&needle)
                || arc.title.to_lowercase().contains(&needle)
        });
        if all_arcs.is_empty() {
            return Err(format!("No --airp-e2e arcs matched --case '{filter}'"));
        }
    }

    let mut rng = SplitMix64::new(cli.sample_seed ^ 0xA1B2_C3D4_E5F6_0123);
    let mut arc_reports = Vec::with_capacity(all_arcs.len());
    let provider_llm = live_llm_client.map(Arc::as_ref);
    let judge_llm_opt: Option<&dyn WorldCompilerLlmClient> = if !cli.dry_run {
        provider_llm.map(|c| c as &dyn WorldCompilerLlmClient)
    } else {
        None
    };

    for arc in &all_arcs {
        let stack = build_semantics_audit_harness_with_route(
            cli.real_local_embeddings,
            remote_embed_cfg.as_ref(),
            remote_embed_route.clone(),
            None,
            llm_for_cc.clone(),
        )?;

        let mut scoped_books = Vec::with_capacity(arc.books.len());
        let mut book_names = Vec::with_capacity(arc.books.len());
        let mut raw_worldbook_tokens = 0usize;
        for (scope, book_name, entries) in &arc.books {
            raw_worldbook_tokens += entries.iter().map(|e| e.token_count).sum::<usize>();
            stack
                .world_info_repo
                .replace_book_entries(book_name, entries.clone(), WorldBookReplaceMode::Upsert)
                .await
                .map_err(|err| format!("airp-e2e seed book '{book_name}' failed: {err}"))?;
            scoped_books.push((*scope, book_name.clone()));
            book_names.push(book_name.clone());
        }

        stack
            .world_compiler_service
            .compile_books(
                &book_names,
                &CompileBooksOptions {
                    sync_unit_vectors: true,
                    ..Default::default()
                },
                None,
            )
            .await
            .map_err(|err| format!("airp-e2e warm compile_books failed: {err}"))?;
        let _ = wait_for_in_flight_unit_vector_syncs(&stack, Duration::from_secs(30)).await;

        let mut legacy_history = Vec::<(String, String)>::new();
        let mut compiler_history = Vec::<(String, String)>::new();
        let mut turn_comparisons = Vec::with_capacity(arc.turns.len());
        let mut pw_compiler_wins = 0usize;
        let mut pw_ties = 0usize;
        let mut pw_legacy_wins = 0usize;
        let mut pw_errors = 0usize;
        let mut arc_judge_tokens = 0usize;
        let mut aborted_on_turn = None;

        println!("\n{}", "=".repeat(132));
        println!(
            "AIRP E2E BLIND ARC [{}] ({} turns | raw_worldbook ~{} tok | exp={}) — {}",
            arc.arc_id,
            arc.turns.len(),
            raw_worldbook_tokens,
            experimental_mode_label,
            arc.title
        );
        println!("{}", "=".repeat(132));

        for (idx, turn) in arc.turns.iter().enumerate() {
            let turn_index = idx + 1;
            let (mut legacy_metrics, legacy_reply) = run_track_turn(
                "Legacy",
                WorldInfoCompilerMode::Legacy,
                effective_model,
                arc,
                turn,
                &scoped_books,
                &legacy_history,
                cli,
                &stack,
                provider_llm,
            )
            .await?;

            let (mut compiler_metrics, compiler_reply) = run_track_turn(
                experimental_mode_label,
                experimental_compiler_mode,
                effective_model,
                arc,
                turn,
                &scoped_books,
                &compiler_history,
                cli,
                &stack,
                provider_llm,
            )
            .await?;

            let mut pairwise_blind = None;
            let mut turn_judge_tokens = 0usize;
            if let Some(judge_llm) = judge_llm_opt {
                if legacy_metrics.error.is_none() {
                    let (verdict, tok) = judge_single_turn_blind(
                        judge_llm,
                        arc.title,
                        turn,
                        &legacy_history,
                        &legacy_reply,
                        &legacy_metrics,
                    )
                    .await;
                    turn_judge_tokens += tok;
                    legacy_metrics.judge_5dim = Some(verdict);
                }
                if compiler_metrics.error.is_none() {
                    let (verdict, tok) = judge_single_turn_blind(
                        judge_llm,
                        arc.title,
                        turn,
                        &compiler_history,
                        &compiler_reply,
                        &compiler_metrics,
                    )
                    .await;
                    turn_judge_tokens += tok;
                    compiler_metrics.judge_5dim = Some(verdict);
                }
                if should_roll_forward_after_turn(
                    &legacy_metrics,
                    &compiler_metrics,
                    &legacy_reply,
                    &compiler_reply,
                ) {
                    let compiler_is_a = (rng.next_u64() & 1) == 0;
                    let (pw, tok) = judge_pairwise_blind(
                        judge_llm,
                        arc.title,
                        turn,
                        &legacy_history,
                        &legacy_reply,
                        &compiler_history,
                        &compiler_reply,
                        compiler_is_a,
                    )
                    .await;
                    turn_judge_tokens += tok;
                    match pw.winner {
                        PairwiseWinner::CompilerLlm => pw_compiler_wins += 1,
                        PairwiseWinner::Tie => pw_ties += 1,
                        PairwiseWinner::Legacy => pw_legacy_wins += 1,
                        PairwiseWinner::JudgeError => pw_errors += 1,
                    }
                    pairwise_blind = Some(pw);
                }
            }
            arc_judge_tokens += turn_judge_tokens;

            let leg_j = legacy_metrics
                .judge_5dim
                .as_ref()
                .map_or_else(|| "-".to_string(), |v| format!("{}/10", v.total_score()));
            let cmp_j = compiler_metrics
                .judge_5dim
                .as_ref()
                .map_or_else(|| "-".to_string(), |v| format!("{}/10", v.total_score()));
            let pw_label = pairwise_blind.as_ref().map_or("-", |pw| match pw.winner {
                PairwiseWinner::CompilerLlm => "COMPILER_WIN",
                PairwiseWinner::Legacy => "LEGACY_WIN",
                PairwiseWinner::Tie => "TIE",
                PairwiseWinner::JudgeError => "JUDGE_ERR",
            });
            println!(
                "  T{:02} {:<38} | Leg: {:>4}tok {:>4}ms J:{:>5} Ctx:{}/{} | Cmp: {:>4}tok {:>4}ms J:{:>5} Ctx:{}/{} | Blind: {}",
                turn_index,
                clip_inline_chars(turn.turn_id, 38),
                legacy_metrics.brief_or_wi_tokens,
                legacy_metrics.plan_latency_ms,
                leg_j,
                legacy_metrics.context_markers_hit,
                legacy_metrics.context_markers_total,
                compiler_metrics.brief_or_wi_tokens,
                compiler_metrics.plan_latency_ms,
                cmp_j,
                compiler_metrics.context_markers_hit,
                compiler_metrics.context_markers_total,
                pw_label,
            );

            let can_continue = should_roll_forward_after_turn(
                &legacy_metrics,
                &compiler_metrics,
                &legacy_reply,
                &compiler_reply,
            );
            turn_comparisons.push(AirpE2eTurnComparison {
                turn_index,
                turn_id: turn.turn_id.to_string(),
                focus: turn.focus.to_string(),
                user_input: turn.user_input.to_string(),
                legacy: legacy_metrics,
                compiler_llm: compiler_metrics,
                pairwise_blind,
                judge_billed_tokens: turn_judge_tokens,
            });

            if !can_continue {
                aborted_on_turn = Some(turn_index);
                println!(
                    "  [ABORTED ARC] Turn {turn_index} encountered a Writer error or empty reply; halting arc to prevent empty assistant history pollution."
                );
                break;
            }

            legacy_history.push(("user".to_string(), turn.user_input.to_string()));
            legacy_history.push(("assistant".to_string(), legacy_reply));
            compiler_history.push(("user".to_string(), turn.user_input.to_string()));
            compiler_history.push(("assistant".to_string(), compiler_reply));
        }

        let leg_refs: Vec<&AirpE2eTrackTurnMetrics> =
            turn_comparisons.iter().map(|t| &t.legacy).collect();
        let cmp_refs: Vec<&AirpE2eTrackTurnMetrics> =
            turn_comparisons.iter().map(|t| &t.compiler_llm).collect();
        let legacy_summary = summarize_track("Legacy", &leg_refs);
        let compiler_llm_summary = summarize_track(experimental_mode_label, &cmp_refs);

        arc_reports.push(AirpE2eArcReport {
            arc_id: arc.arc_id.to_string(),
            title: arc.title.to_string(),
            description: arc.description.to_string(),
            expected_turns: arc.turns.len(),
            total_turns: turn_comparisons.len(),
            aborted_on_turn,
            raw_worldbook_tokens,
            legacy_summary,
            compiler_llm_summary,
            pairwise_compiler_wins: pw_compiler_wins,
            pairwise_ties: pw_ties,
            pairwise_legacy_wins: pw_legacy_wins,
            pairwise_errors: pw_errors,
            total_judge_billed_tokens: arc_judge_tokens,
            turns: turn_comparisons,
        });
    }

    let all_leg: Vec<&AirpE2eTrackTurnMetrics> = arc_reports
        .iter()
        .flat_map(|a| a.turns.iter().map(|t| &t.legacy))
        .collect();
    let all_cmp: Vec<&AirpE2eTrackTurnMetrics> = arc_reports
        .iter()
        .flat_map(|a| a.turns.iter().map(|t| &t.compiler_llm))
        .collect();
    let legacy_overall = summarize_track("Legacy", &all_leg);
    let compiler_llm_overall = summarize_track(experimental_mode_label, &all_cmp);

    let pairwise_compiler_wins: usize = arc_reports.iter().map(|a| a.pairwise_compiler_wins).sum();
    let pairwise_ties: usize = arc_reports.iter().map(|a| a.pairwise_ties).sum();
    let pairwise_legacy_wins: usize = arc_reports.iter().map(|a| a.pairwise_legacy_wins).sum();
    let pairwise_errors: usize = arc_reports.iter().map(|a| a.pairwise_errors).sum();
    let total_judge_billed_tokens: usize = arc_reports
        .iter()
        .map(|a| a.total_judge_billed_tokens)
        .sum();
    let expected_turns: usize = arc_reports.iter().map(|a| a.expected_turns).sum();
    let total_turns: usize = arc_reports.iter().map(|a| a.total_turns).sum();
    let any_arc_aborted = arc_reports.iter().any(|a| a.aborted_on_turn.is_some());

    let (evaluation_valid, hard_constraints_passed, comparative_passed) = compute_suite_verdict(
        cli.dry_run,
        expected_turns,
        total_turns,
        any_arc_aborted,
        &legacy_overall,
        &compiler_llm_overall,
        PairwiseTally {
            compiler_wins: pairwise_compiler_wins,
            ties: pairwise_ties,
            legacy_wins: pairwise_legacy_wins,
            errors: pairwise_errors,
        },
    );
    let all_passed = evaluation_valid && hard_constraints_passed && comparative_passed;

    let embedding_mode = remote_embed_label.unwrap_or_else(|| {
        eval_embedding_mode_label(cli.real_local_embeddings, remote_embed_cfg.as_ref())
    });
    let runner_mode = if cli.dry_run {
        if remote_embed_cfg.is_some() || remote_embed_route.is_some() {
            "dry-run-remote-embed"
        } else {
            "offline-dry-run"
        }
    } else {
        "live-blind-e2e"
    };
    let token_budget_label = cli.budget.map_or_else(
        || format!("elastic({DEFAULT_EVAL_AVAILABLE_CONTEXT_TOKENS}ctx)"),
        |b| b.to_string(),
    );

    Ok(AirpE2eSuiteReport {
        runner_mode: runner_mode.to_string(),
        experimental_mode: experimental_mode_label.to_string(),
        source_mode: source_mode.to_string(),
        model: effective_model.to_string(),
        embedding_mode,
        tokens_are_simulated: cli.dry_run,
        token_budget_label,
        sample_seed: cli.sample_seed,
        total_arcs: arc_reports.len(),
        expected_turns,
        total_turns,
        legacy_overall,
        compiler_llm_overall,
        pairwise_compiler_wins,
        pairwise_ties,
        pairwise_legacy_wins,
        pairwise_errors,
        total_judge_billed_tokens,
        evaluation_valid,
        hard_constraints_passed,
        comparative_passed,
        all_passed,
        arcs: arc_reports,
    })
}

pub(crate) fn print_airp_e2e_report(report: &AirpE2eSuiteReport) {
    println!("\n{}", "=".repeat(144));
    println!(
        "AIRP E2E MULTI-TURN DOUBLE-BLIND SUMMARY (mode={} | exp={} | model={} | embed={} | arcs={} | turns={}/{} | seed={})",
        report.runner_mode,
        report.experimental_mode,
        report.model,
        report.embedding_mode,
        report.total_arcs,
        report.total_turns,
        report.expected_turns,
        report.sample_seed,
    );
    println!("{}", "=".repeat(144));
    println!(
        "{:<16} | {:>10} | {:>8} | {:>8} | {:>8} | {:>6} | {:>7} | {:>9} | {:>11} | {:>11} | {:>6} | {:>6}",
        "Track",
        "JudgePass",
        "5Dim/10",
        "CtxMark",
        "WrtMark",
        "Leaks",
        "Banned",
        "AvgWITok",
        "RunBillTok",
        "PlanP50/95",
        "MemHit",
        "TmOut",
    );
    println!("{}", "-".repeat(144));
    for s in [&report.legacy_overall, &report.compiler_llm_overall] {
        println!(
            "{:<16} | {:>4}/{:<5} | {:>8.2} | {:>3}/{:<4} | {:>3}/{:<4} | {:>6} | {:>7} | {:>9} | {:>11} | {:>4}/{:<6} | {:>6} | {:>6}",
            s.mode,
            s.judge_turns_passed,
            s.judge_turns_valid,
            s.avg_5dim_score_out_of_10,
            s.context_markers_hit,
            s.context_markers_total,
            s.required_markers_hit,
            s.required_markers_total,
            s.forbidden_spoilers_total,
            s.banned_style_violations_total,
            s.avg_wi_tokens,
            s.total_runtime_billed_tokens,
            s.plan_ms_p50,
            s.plan_ms_p95,
            s.turn_memory_hits,
            s.timeouts,
        );
    }
    println!("{}", "-".repeat(144));
    println!(
        "PAIRWISE DOUBLE-BLIND: {} WINS={} | TIES={} | Legacy WINS={} | JudgeErr={} | EvalJudgeTok={} | Valid={} Hard={} Cmp={} => Overall={}",
        report.experimental_mode,
        report.pairwise_compiler_wins,
        report.pairwise_ties,
        report.pairwise_legacy_wins,
        report.pairwise_errors,
        report.total_judge_billed_tokens,
        report.evaluation_valid,
        report.hard_constraints_passed,
        report.comparative_passed,
        if report.all_passed { "PASS" } else { "FAIL" },
    );
    println!("{}", "=".repeat(144));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dummy_summary(
        mode: &str,
        turns: usize,
        judge_valid: usize,
        judge_passed: usize,
        avg_score: f64,
    ) -> AirpE2eTrackSummary {
        AirpE2eTrackSummary {
            mode: mode.to_string(),
            turns_completed: turns,
            timeouts: 0,
            errors: 0,
            context_markers_hit: 5,
            context_markers_total: 5,
            required_markers_hit: 5,
            required_markers_total: 5,
            forbidden_spoilers_total: 0,
            banned_style_violations_total: 0,
            judge_turns_passed: judge_passed,
            judge_turns_valid: judge_valid,
            judge_turns_evaluated: turns,
            avg_5dim_score_out_of_10: avg_score,
            avg_wi_tokens: 400,
            total_agent_tokens: 1000,
            total_writer_tokens: 2000,
            total_runtime_billed_tokens: 3000,
            total_simulated_tokens: 0,
            plan_ms_p50: 100,
            plan_ms_p95: 200,
            writer_ms_p50: 500,
            turn_memory_hits: 3,
            query_embed_cache_hits: 2,
        }
    }

    #[test]
    fn airp_e2e_judge_parsers_reject_invalid_scores_and_unmap_swapped_winners() {
        // 1. Out-of-range score (>2) MUST fail closed (never clamp to max 2).
        assert!(
            parse_five_dim_verdict(
                r#"{"fact_accuracy":5,"rule_execution":2,"continuity":2,"style_fidelity":2,"no_leak":2,"overall_pass":true,"reason":"bad range"}"#,
            )
            .is_err(),
            "out-of-range judge score must be rejected as parse error"
        );

        // 2. Any 0 dimension fails closed overall_pass while remaining judge_valid=true.
        let zero_dim = parse_five_dim_verdict(
            r#"{"fact_accuracy":2,"rule_execution":2,"continuity":0,"style_fidelity":2,"no_leak":2,"overall_pass":true,"reason":"NPC resurrected"}"#,
        )
        .expect("parse zero continuity");
        assert!(zero_dim.judge_valid);
        assert!(
            !zero_dim.overall_pass,
            "any 0 dimension must fail-closed overall_pass"
        );
        assert_eq!(zero_dim.total_score(), 8);

        let good = parse_five_dim_verdict(
            "```json\n{\"fact_accuracy\":2,\"rule_execution\":2,\"continuity\":2,\"style_fidelity\":2,\"no_leak\":2,\"overall_pass\":true,\"reason\":\"clean\"}\n```",
        )
        .expect("parse fenced json");
        assert!(good.judge_valid && good.overall_pass);
        assert_eq!(good.total_score(), 10);

        assert!(parse_five_dim_verdict("not json at all").is_err());

        // 3. Pairwise blind winner unmapping respects position swap strictly.
        let a_when_compiler_a =
            parse_pairwise_blind_verdict(r#"{"winner":"A","reason":"better rules"}"#, true)
                .unwrap();
        assert_eq!(a_when_compiler_a.winner, PairwiseWinner::CompilerLlm);
        assert_eq!(a_when_compiler_a.compiler_presented_as, "A");

        let a_when_compiler_b =
            parse_pairwise_blind_verdict(r#"{"winner":"A","reason":"better rules"}"#, false)
                .unwrap();
        assert_eq!(a_when_compiler_b.winner, PairwiseWinner::Legacy);
        assert_eq!(a_when_compiler_b.compiler_presented_as, "B");

        let b_when_compiler_b =
            parse_pairwise_blind_verdict(r#"{"winner":"B","reason":"zero banned words"}"#, false)
                .unwrap();
        assert_eq!(b_when_compiler_b.winner, PairwiseWinner::CompilerLlm);

        let tie =
            parse_pairwise_blind_verdict(r#"{"winner":"tie","reason":"even"}"#, true).unwrap();
        assert_eq!(tie.winner, PairwiseWinner::Tie);
    }

    #[test]
    fn airp_e2e_verdict_fails_closed_on_judge_failures_and_hard_violations() {
        // Regression 1: All judges failed (both 0 score, both 0 wins) MUST NOT pass.
        let leg_failed = dummy_summary("Legacy", 4, 0, 0, 0.0);
        let cmp_failed = dummy_summary("CompilerLlm", 4, 0, 0, 0.0);
        let (valid, hard, _) = compute_suite_verdict(
            false,
            4,
            4,
            false,
            &leg_failed,
            &cmp_failed,
            PairwiseTally {
                errors: 4,
                ..Default::default()
            },
        );
        assert!(!valid, "failed judges must set evaluation_valid=false");
        assert!(
            !hard,
            "unverified turns must set hard_constraints_passed=false"
        );

        // Regression 2: Compiler has higher average score & wins, but has a banned word or missing
        // marker -> hard_constraints_passed MUST be false.
        let leg_ok = dummy_summary("Legacy", 4, 4, 3, 7.5);
        let mut cmp_banned = dummy_summary("CompilerLlm", 4, 4, 4, 9.5);
        cmp_banned.banned_style_violations_total = 1;
        let (valid, hard, cmp_win) = compute_suite_verdict(
            false,
            4,
            4,
            false,
            &leg_ok,
            &cmp_banned,
            PairwiseTally {
                compiler_wins: 3,
                ties: 1,
                ..Default::default()
            },
        );
        assert!(valid && cmp_win);
        assert!(
            !hard,
            "banned style word violation must fail hard_constraints_passed even with higher score"
        );

        let mut cmp_missing_marker = dummy_summary("CompilerLlm", 4, 4, 4, 9.5);
        cmp_missing_marker.required_markers_hit = 4;
        let (_, hard_marker, _) = compute_suite_verdict(
            false,
            4,
            4,
            false,
            &leg_ok,
            &cmp_missing_marker,
            PairwiseTally {
                compiler_wins: 3,
                ties: 1,
                ..Default::default()
            },
        );
        assert!(
            !hard_marker,
            "missing required marker must fail hard_constraints_passed"
        );

        // Regression 5: Aborted arc after mid-arc Writer failure invalidates evaluation.
        let leg_clean = dummy_summary("Legacy", 4, 4, 4, 8.0);
        let cmp_clean = dummy_summary("CompilerLlm", 4, 4, 4, 9.5);
        let (valid_aborted, _, _) = compute_suite_verdict(
            false,
            4,
            3,
            true,
            &leg_clean,
            &cmp_clean,
            PairwiseTally {
                compiler_wins: 2,
                ties: 1,
                ..Default::default()
            },
        );
        assert!(
            !valid_aborted,
            "aborted arc must never pass evaluation_valid"
        );
    }

    #[test]
    fn airp_e2e_pairwise_prompt_binds_each_tracks_history_and_reply_when_swapped() {
        let turn = E2eTurnSpec {
            turn_id: "t08_minimal_ack_continuation",
            focus: "极简续写",
            user_input: "继续。",
            judge_rubric: vec!["承接各自前文"],
            context_markers: vec![],
            required_markers: vec![],
            forbidden_spoilers: vec![],
            banned_style_words: vec![],
        };
        let legacy_hist = vec![(
            "assistant".to_string(),
            "LEGACY_HIST_UNIQUE_WATCH".to_string(),
        )];
        let compiler_hist = vec![(
            "assistant".to_string(),
            "COMPILER_HIST_UNIQUE_LETTER".to_string(),
        )];

        // compiler_is_a = true -> Sample A has compiler history + reply; Sample B has legacy history + reply.
        let prompt_cmp_a = build_pairwise_blind_prompt(
            "Arc",
            &turn,
            &legacy_hist,
            "LEGACY_REPLY_ONLY",
            &compiler_hist,
            "COMPILER_REPLY_ONLY",
            true,
        );
        let sample_b_pos = prompt_cmp_a.find("=== Sample B").unwrap();
        let part_a = &prompt_cmp_a[..sample_b_pos];
        let part_b = &prompt_cmp_a[sample_b_pos..];
        assert!(
            part_a.contains("COMPILER_HIST_UNIQUE_LETTER")
                && part_a.contains("COMPILER_REPLY_ONLY")
        );
        assert!(
            !part_a.contains("LEGACY_HIST_UNIQUE_WATCH") && !part_a.contains("LEGACY_REPLY_ONLY")
        );
        assert!(
            part_b.contains("LEGACY_HIST_UNIQUE_WATCH") && part_b.contains("LEGACY_REPLY_ONLY")
        );
        assert!(
            !part_b.contains("COMPILER_HIST_UNIQUE_LETTER")
                && !part_b.contains("COMPILER_REPLY_ONLY")
        );

        // compiler_is_a = false -> Sample A has legacy history + reply; Sample B has compiler history + reply.
        let prompt_leg_a = build_pairwise_blind_prompt(
            "Arc",
            &turn,
            &legacy_hist,
            "LEGACY_REPLY_ONLY",
            &compiler_hist,
            "COMPILER_REPLY_ONLY",
            false,
        );
        let sample_b_pos = prompt_leg_a.find("=== Sample B").unwrap();
        let part_a = &prompt_leg_a[..sample_b_pos];
        let part_b = &prompt_leg_a[sample_b_pos..];
        assert!(
            part_a.contains("LEGACY_HIST_UNIQUE_WATCH") && part_a.contains("LEGACY_REPLY_ONLY")
        );
        assert!(
            part_b.contains("COMPILER_HIST_UNIQUE_LETTER")
                && part_b.contains("COMPILER_REPLY_ONLY")
        );
    }

    #[test]
    fn airp_e2e_telemetry_parser_aligns_with_production_timeout_memory_and_cache_diagnostics() {
        // Summary line alone with `agent_timeout_ms=12000` must NOT trigger `timed_out=true`,
        // while `turn_mem_hit=true` and `planner vector_query_embed_cache: hits=2` MUST be parsed.
        let normal_diags = vec![
            "world_compiler: mode=CompilerLlm llm=true brief_tokens=512 agent_timeout_ms=12000 agent_steps=1 agent_tools=0 agent_prompt_tok=900 agent_completion_tok=120 llm_ms=1500 turn_mem_hit=true turn_mem_reused=3".to_string(),
            "planner vector_query_embed_cache: hits=2 misses=0".to_string(),
        ];
        let parsed = parse_world_compiler_diag_telemetry(&normal_diags);
        assert!(parsed.turn_memory_hit);
        assert_eq!(parsed.query_embed_cache_hits, 2);
        assert!(
            !parsed.timed_out,
            "config field agent_timeout_ms=12000 must never be mistaken for a timeout"
        );

        // Production agent timeout, tool timeout, conditional-expansion timeout, turn-offers
        // timeout, and 1-hop router timeout lines MUST all set `timed_out=true`.
        for timeout_line in [
            "planner agent_timeout (step=2/3, budget_ms=12000); fell back to local planner",
            "planner agent_tool_timeout (step=1/3, budget_ms=12000); fell back to local planner",
            "planner finish_conditional_expansion_timeout (budget_ms=12000); fell back to local planner",
            "planner turn_offers_timeout (budget_ms=12000)",
            "router_1hop_lookup_timeout (budget_ms=12000)",
        ] {
            let diags = vec![
                "world_compiler: mode=CompilerLlm llm=true brief_tokens=300 agent_timeout_ms=12000 turn_mem_hit=false".to_string(),
                timeout_line.to_string(),
            ];
            let p = parse_world_compiler_diag_telemetry(&diags);
            assert!(
                p.timed_out,
                "expected timed_out=true for production diagnostic: {timeout_line}"
            );
            assert!(!p.turn_memory_hit);
        }

        // Normal early convergence must NOT be misclassified as a hard timeout.
        let converge_diags = vec![
            "world_compiler: mode=CompilerLlm llm=true brief_tokens=300 agent_timeout_ms=12000 turn_mem_hit=true".to_string(),
            "planner agent_budget_early_converge: remaining_ms=2400".to_string(),
        ];
        let p_conv = parse_world_compiler_diag_telemetry(&converge_diags);
        assert!(!p_conv.timed_out);
        assert!(p_conv.turn_memory_hit);
    }

    #[test]
    fn airp_e2e_combined_standalone_cli_dry_run_skips_live_provider_and_standard_cases() {
        let combined = CliArgs::parse_from(["--airp-e2e", "--airp-multiturn", "--dry-run"])
            .expect("parse combined standalone flags");
        assert!(combined.has_standalone_suite());
        assert!(combined.is_standalone_suites_only());
        assert!(
            !combined.needs_live_llm(),
            "combined dry-run standalone suites must not initialize live provider"
        );
        assert!(!combined.use_llm_compile());

        let combined_live = CliArgs::parse_from(["--airp-e2e", "--airp-multiturn"])
            .expect("parse combined live standalone flags");
        assert!(combined_live.is_standalone_suites_only());
        assert!(combined_live.needs_live_llm());
        assert!(!combined_live.use_llm_compile());

        // Legacy standalone `--semantics-audit` precedence with `--real-arknights-tavern`:
        // dispatch (`is_standalone_suites_only`) and DB gating (`needs_isolated_db`) MUST agree.
        let legacy_audit = CliArgs::parse_from([
            "--real-arknights-tavern",
            "--no-llm-plan",
            "--semantics-audit",
        ])
        .expect("parse legacy semantics-audit with real-arknights-tavern");
        assert!(legacy_audit.is_semantics_audit_only());
        assert!(legacy_audit.is_standalone_suites_only());
        assert!(!legacy_audit.needs_isolated_db());
        assert!(!legacy_audit.needs_live_llm());
    }

    #[test]
    fn airp_e2e_roll_forward_guard_blocks_writer_error_or_empty_reply() {
        let mut ok_m = AirpE2eTrackTurnMetrics {
            mode: "Legacy".to_string(),
            plan_latency_ms: 5,
            local_stage_ms: 5,
            llm_stage_ms: 0,
            writer_latency_ms: 100,
            brief_or_wi_tokens: 100,
            agent_prompt_tokens: 0,
            agent_completion_tokens: 0,
            writer_prompt_tokens: 100,
            writer_completion_tokens: 20,
            runtime_billed_tokens: 120,
            simulated_tokens: 0,
            agent_steps_used: 0,
            agent_tool_calls: 0,
            turn_memory_hit: false,
            query_embed_cache_hits: 0,
            timed_out: false,
            context_markers_hit: 0,
            context_markers_total: 0,
            missing_context_markers: vec![],
            required_markers_hit: 0,
            required_markers_total: 0,
            missing_required_markers: vec![],
            forbidden_spoilers_found: vec![],
            banned_style_words_found: vec![],
            context_injected_chars: 100,
            writer_reply_preview: "ok".to_string(),
            judge_5dim: None,
            error: None,
        };
        let ok_b = ok_m.clone();
        assert!(should_roll_forward_after_turn(
            &ok_m, &ok_b, "reply a", "reply b"
        ));
        assert!(!should_roll_forward_after_turn(
            &ok_m, &ok_b, "   ", "reply b"
        ));
        ok_m.error = Some("network timeout".to_string());
        assert!(!should_roll_forward_after_turn(
            &ok_m, &ok_b, "reply a", "reply b"
        ));
    }

    #[test]
    fn airp_e2e_dry_run_executes_both_14turn_tracks_through_context_compiler_service() {
        let cli =
            CliArgs::parse_from(["--airp-e2e", "--dry-run"]).expect("parse --airp-e2e --dry-run");
        let report = std::thread::Builder::new()
            .name("airp-e2e-dry-run-test".to_string())
            .stack_size(16 * 1024 * 1024)
            .spawn(move || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .expect("build current-thread runtime")
                    .block_on(Box::pin(run_airp_e2e_suite(
                        &cli,
                        "offline-dry-run",
                        "resolved-test-model",
                        None,
                        None,
                    )))
            })
            .expect("spawn airp-e2e dry-run thread")
            .join()
            .expect("join airp-e2e dry-run thread")
            .expect("airp-e2e dry-run succeeds");

        assert_eq!(report.experimental_mode, "CompilerLocal");
        assert_eq!(report.model, "resolved-test-model");
        assert!(report.tokens_are_simulated);
        assert_eq!(report.legacy_overall.total_runtime_billed_tokens, 0);
        assert_eq!(report.compiler_llm_overall.total_runtime_billed_tokens, 0);
        assert_eq!(report.total_arcs, 2);
        assert_eq!(report.expected_turns, 14);
        assert_eq!(report.total_turns, 14);
        assert_eq!(report.legacy_overall.turns_completed, 14);
        assert_eq!(report.compiler_llm_overall.turns_completed, 14);
        assert!(report.evaluation_valid);
        assert!(report.all_passed);
        assert!(
            report.arcs[1].raw_worldbook_tokens >= 1200,
            "Arc B must test a real >1200 tok constant book"
        );
        assert!(
            report.compiler_llm_overall.avg_wi_tokens < report.legacy_overall.avg_wi_tokens,
            "Compiler ({}) must compress average WI tokens below Legacy ({})",
            report.compiler_llm_overall.avg_wi_tokens,
            report.legacy_overall.avg_wi_tokens
        );
        // Verify T7 librarian-boundary prompt no longer hints death via "生前".
        assert!(
            !report.arcs[0].turns[6].user_input.contains("生前"),
            "T7 user_input must not hint NPC death directly"
        );
    }
}
