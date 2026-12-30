//! Per-turn External World Environment (E), Planned Reconstruction, and 1-hop RLM
//! atomic verbatim closure producing a single budgeted `<scene_brief>`.

use std::collections::{HashMap, HashSet};
use std::time::Instant;

use serde::Deserialize;

use crate::errors::ApplicationError;
use tt_domain::models::world_info::compiler::{
    BriefItem, CompiledBookManifest, CompiledEntryRecord, CompiledTriple, CompiledUnit,
    EntryAudience, EntrySemanticRole, KeyQuality, PlannedBriefSections, PprConfig, PprEdge,
    RenderedSceneBrief, UnitKind, classify_key, deduplicate_skill_units,
    detect_entry_role_and_audience, render_scene_brief, run_personalized_pagerank,
    split_compound_world_key,
};
use tt_domain::models::world_info::distill::{
    estimate_tokens_fast, sha256_hex, truncate_to_token_budget,
};
use tt_domain::models::world_info::{WorldBookScope, WorldEntry};

use super::llm_client::{
    CompilerLlmRequest, WorldCompilerLlmClient, sanitize_error_for_log, sanitize_text_for_log,
};
use super::offline_compiler::{CompileBooksOptions, effective_entry_sha256, is_entry_ir_fresh};
use super::{WorldCompilerService, extract_json_object_str};

const DEFAULT_ELASTIC_SAFETY_CEILING: usize = 6000;
const ELASTIC_CEILING_MIN_TOKENS: usize = 2500;
const ELASTIC_CEILING_MAX_TOKENS: usize = 16_000;
const ELASTIC_CEILING_CONTEXT_RATIO_PCT: usize = 30;
const MAX_CANDIDATE_SLATE: usize = 26;
const MAX_CORE_SKILL_CANDIDATES: usize = 10;
const MAX_TURN_CONTRACT_RESERVED_CANDIDATES: usize = 6;
const MAX_MECHANICS_RESERVED_CANDIDATES: usize = 6;
const MAX_SENSORY_SKILL_CANDIDATES: usize = 2;
const MAX_SENSORY_SKILL_CANDIDATES_SENSUAL: usize = 6;
const DEFAULT_SENSORY_EXCLUSIVE_GROUP: &str = "skill:sensory_craft";
const SENSUAL_COOCCURRENCE_MAX_CHAR_GAP: usize = 18;
const MAX_VERBATIM_SPANS: usize = 6;
const MAX_VERBATIM_SPAN_TOKENS: usize = 900;
const VERBATIM_COMPRESSION_GAP_TOKENS: usize = 80;
const MECHANICS_VERBATIM_COMPRESSION_GAP_TOKENS: usize = 35;
const MAX_MECHANICS_CLOSURE_UNITS_PER_ENTRY: usize = 6;
const COMPACT_ATOMIC_MECHANICS_MAX_UNITS: usize = 4;
const COMPACT_ATOMIC_MECHANICS_MAX_TOKENS: usize = 1200;
const COARSE_FTS_HYDRATE_MAX_ENTRIES: usize = 20;
const COARSE_FTS_HYDRATE_SCAN_UNITS_PER_ENTRY: usize = 40;
const COARSE_FTS_HYDRATE_MAX_SIBLINGS_PER_ENTRY: usize = 3;
const RECONSTRUCTOR_MAX_TOKENS: u32 = 1400;
const DIAGNOSTIC_PREVIEW_MAX_CHARS: usize = 80;
const COARSE_PREFILTER_UNIT_THRESHOLD: usize = 250;
const FTS_SEARCH_LIMIT: usize = 60;
const MAX_FTS_QUERY_TERMS: usize = 18;
const MAX_FTS_SHORT_CJK_TERMS: usize = 6;
const CONTINUATION_USER_HEAD_BASE_TERMS: usize = 6;
const CONTINUATION_PREV_USER_RESERVED_TERMS: usize = 6;
const EXACT_KEY_SLATE_CAP: usize = 4;
const GIANT_ENTRY_UNIT_THRESHOLD: usize = 24;
const GIANT_ENTRY_INITIAL_UNITS: usize = 16;
const GIANT_ENTRY_MATCHED_UNITS_CAP: usize = 16;
const COARSE_MAX_PINNED_TURN_CONTRACT_UNITS: usize = 24;
const COARSE_MAX_MECHANICS_ENTRIES: usize = 30;
const COARSE_MAX_QUARANTINED_ENTRIES: usize = 40;
const COARSE_MAX_CONSTANT_UNITS: usize = 40;
const COARSE_MAX_SENSUAL_CONSTANT_UNITS: usize = 12;
const COARSE_MAX_SENSORY_UNITS_ORDINARY: usize = 4;
const COARSE_MAX_DIRECT_SENSORY_UNITS_ORDINARY: usize = 6;
const COARSE_MAX_SENSORY_UNITS_SENSUAL: usize = 36;
const COARSE_MAX_EXACT_SENSORY_UNITS_PER_ENTRY: usize = 4;
const COARSE_MAX_ANCHOR_UNITS: usize = 60;
const COARSE_MAX_TRIPLE_EXPANSION_UNITS: usize = 60;
const LOCAL_PPR_MAX_ACTIVE_TRIPLES: usize = 2000;
const LOCAL_PPR_MAX_BRIDGE_TRIPLES: usize = 500;

const CJK_HARD_FUNCTION_CHARS: &[char] = &[
    '的', '了', '是', '在', '有', '和', '与', '或', '把', '被', '给', '让', '向', '从', '到', '对',
    '为', '就', '都', '也', '还', '很', '太', '最', '这', '那', '个', '位', '种', '套', '些', '吗',
    '呢', '吧', '啊', '呀', '您', '我', '你', '他', '她', '它', '们', '上', '下', '里', '中', '后',
    '前', '过', '着', '么', '什', '怎', '哪', '谁', '请', '帮', '问', '总', '常', '先', '再', '又',
    '已', '正',
];

const CJK_SOFT_AUX_CHARS: &[char] = &['会', '能', '要', '想', '说', '看', '听', '知', '道'];

const CJK_STOP_NGRAMS: &[&str] = &[
    "我们", "你们", "他们", "她们", "它们", "什么", "怎么", "怎样", "为什么", "一个", "这个",
    "那个", "这里", "那里", "没有", "可以", "已经", "因为", "所以", "但是", "如果", "时候",
    "这样", "那样", "还是", "或者", "不是", "就是", "一下", "一直", "开始", "知道", "觉得",
    "今天", "昨天", "明天", "今年", "去年", "明年", "现在", "刚才", "以后", "之前", "大家",
    "自己", "事情", "地方", "问题", "时间", "东西", "喜欢", "准备", "打算", "需要", "应该",
    "正在", "突然", "非常", "有点", "一些", "一点", "一下", "出来", "起来", "下去", "回来",
];

const ASCII_STOP_WORDS: &[&str] = &[
    "the", "and", "for", "that", "this", "with", "from", "have", "what", "when", "where",
    "which", "about", "there", "their", "they", "them", "then", "than", "into", "onto", "your",
    "you", "are", "was", "were", "will", "would", "could", "should", "been", "being", "does",
    "did", "not", "but", "all", "any", "can", "had", "has", "her", "his", "its", "our", "out",
    "she", "too", "who", "why", "how", "just", "like", "more", "some", "very", "also",
];

const MUNDANE_SENSORY_FALSE_POSITIVE_KEYS: &[&str] = &[
    "鞋子", "袜子", "衣服", "外套", "裤子", "裙子", "头发", "手指", "皮肤", "呼吸", "眼神",
    "脚步", "声音", "嘴唇", "光线", "空气", "味道", "温度", "冷雨", "下雨", "窗外", "烛台",
    "脱下", "机械", "会议", "按摩", "吃醋", "纱裙", "旗袍", "手套", "靴子", "短靴", "长靴",
    "雨靴", "踝靴", "单鞋", "板鞋", "运动鞋", "帆布鞋", "老爹鞋", "跑步鞋", "凉鞋", "拖鞋",
    "高跟", "皮鞋", "旧皮鞋", "鞋", "袜", "脚", "脚踝", "脚背", "脚底", "脚趾", "脚后跟",
    "小腿", "血管", "青筋", "脱鞋", "shoes", "socks", "clothes", "hair", "hand", "eyes", "voice",
    "breath",
];

const SENSUAL_SCENE_INTENT_CUES: &[&str] = &[
    "亲密", "暧昧", "情欲", "挑逗", "诱惑", "性感", "足控", "私密气味", "足香", "鞋袜气味",
    "恋足", "调教", "榨精", "淫语", "触手", "小玩具", "性癖", "拘束", "足交", "口交", "慢镜头",
    "微距", "特写", "细描", "做爱", "性交", "性爱", "高潮", "潮吹", "射精", "交合", "抽插",
    "榨乳", "吸奶", "催眠", "洗脑", "机械奸", "人外做爱", "人外特化", "跨物种繁衍",
    "跨物种生殖", "异体穿钉", "异体形变", "异卵狂潮", "巨物贯穿", "异种交合", "发情", "媚药",
    "束缚", "捆绑", "拷问", "羞辱", "玩弄", "抖m", "抖s", "主奴", "奴役", "阴蒂", "乳头",
    "小穴", "阴道", "肛门", "肛塞", "跳蛋", "震棒", "按摩棒", "口衔", "口枷", "束胸",
    "鞋交", "肏鞋", "射鞋", "灌精", "口爆", "深喉", "精液", "乳房", "蜜桃臀", "处女膜",
    "私密感官", "情色", "色情", "异位插入", "史莱姆娘", "绝对领域", "桌下调情", "桌下隐秘",
    "物性还原", "气味层次", "sensual", "intimate", "fetish", "erotic", "caress", "nsfw", "bdsm",
    "hypnosis",
];

const TOPIC_PIVOT_CUES: &[&str] = &[
    "离开", "回到", "换个话题", "说回正题", "谈正事", "穿上鞋", "穿好衣服", "整理好衣着",
    "整理好衣服", "收拾完", "第二天", "次日", "梦境彻底消散", "梦境消散", "切换场景",
    "去会议室", "去舰桥", "先不管刚才", "不提刚才", "change topic", "move on", "next day",
];

const DISMISSAL_NEGATION_CUES: &[&str] = &[
    "不提", "别提", "别再提", "不要提", "不要再写", "先不管", "停止", "结束刚才", "忘记刚才",
    "不再提", "no more", "stop talking about", "forget about",
];

const CONTINUATION_ANAPHORA_CUES: &[&str] = &[
    "继续", "接着", "别停", "再多写", "再细写", "再展开", "展开写", "详细说说", "然后呢",
    "后来呢", "刚才", "刚刚", "那个装置", "那个器具", "那个道具", "那种", "这双", "那双",
    "这件", "这套", "二阶段", "后续", "再说", "多写点", "往下写", "continue", "keep going",
    "go on",
];

const MINIMAL_CONTINUATION_ACKS: &[&str] = &[
    "嗯", "嗯嗯", "然后", "接着呢", "继续呢", "go on", "more",
];

// Ordered longest-first so single-pass `starts_with` matches the widest verb at each position.
// ASCII entries require strict left+right ASCII word boundaries (`matches_cue_at`).
const SENSUAL_ACTIVE_FOCUS_VERBS: &[(&str, usize)] = &[
    ("sniffing", 8),
    ("sniffed", 7),
    ("licking", 7),
    ("kissing", 7),
    ("sniffs", 6),
    ("licked", 6),
    ("kissed", 6),
    ("kisses", 6),
    ("sniff", 5),
    ("licks", 5),
    ("lick", 4),
    ("kiss", 4),
    ("凑近闻", 3),
    ("闻了闻", 3),
    ("凑近", 2),
    ("贴近", 2),
    ("轻嗅", 2),
    ("细闻", 2),
    ("嗅着", 2),
    ("闻着", 2),
    ("揉捏", 2),
    ("舔舐", 2),
    ("舔着", 2),
    ("摩挲", 2),
    ("轻吻", 2),
    ("亲吻", 2),
    ("抚摸", 2),
    ("紧贴", 2),
];

// Ordered longest-first; includes everyday footwear/barefoot/stocking nouns so they require
// local active-focus proximity instead of triggering on mundane dressing/bathing sentences.
const SENSUAL_GARMENT_BODY_NOUNS: &[(&str, usize)] = &[
    ("stockings", 9),
    ("barefoot", 8),
    ("袜底", 2),
    ("袜尖", 2),
    ("鞋腔", 2),
    ("脚踝", 2),
    ("脚背", 2),
    ("脚底", 2),
    ("足尖", 2),
    ("脚趾", 2),
    ("足底", 2),
    ("足背", 2),
    ("足弓", 2),
    ("足心", 2),
    ("足踝", 2),
    ("足部", 2),
    ("双足", 2),
    ("玉足", 2),
    ("赤足", 2),
    ("光脚", 2),
    ("裸足", 2),
    ("丝袜", 2),
    ("鞋垫", 2),
    ("手套", 2),
    ("袜", 1),
    ("鞋", 1),
    ("脚", 1),
];

const VERBATIM_DETAIL_QUESTION_CUES: &[&str] = &[
    "编号", "刻着", "什么字", "多少", "原文", "台词", "哪一", "细节", "礼服", "名字", "叫什么",
    "铭文", "型号", "尺寸", "参数", "原话", "配方", "坐标", "口令", "密码", "数值", "条款",
    "全称", "具体", "exact", "verbatim", "quote", "inscription", "number", "code", "detail",
];

const CHARACTER_CUES: &[&str] = &[
    "角色", "人物", "少女", "少年", "干员", "舰娘", "同伴", "外貌", "性格", "口癖", "服装",
    "语音", "character", "persona", "appearance", "personality", "voice",
];

// Synthetic facet-class tags emitted by local_compiler::build_trigger_intents; excluding them
// from PPR graph hubs prevents unrelated entities/skills from short-circuiting through shared
// schema labels like `entity_presence` or `scene_description`.
const SYNTHETIC_FACET_INTENT_LABELS: &[&str] = &[
    "turn_contract", "output_contract", "scene_description", "sensory_detail", "rule_check",
    "state_resolution", "prose_craft", "narration", "world_reference", "fact_lookup",
    "visual_description", "character_intro", "clothing", "wardrobe", "character_reaction",
    "inner_thought", "dialogue", "speech_style", "combat", "skill_use", "social_interaction",
    "character_bond", "lore_recall", "past_events", "entity_presence", "identity",
];

/// Input contract for `WorldCompilerService::plan_world_context`.
#[derive(Debug, Clone)]
pub struct PlannedWorldContextRequest {
    pub scoped_books: Vec<(WorldBookScope, String)>,
    pub chat_history: Vec<(String, String)>,
    pub user_input: String,
    pub active_anchors: Vec<String>,
    pub token_budget: usize,
    pub available_context_tokens: Option<usize>,
    pub use_llm_reconstructor: bool,
    pub enable_atomic_closure: bool,
}

impl Default for PlannedWorldContextRequest {
    fn default() -> Self {
        Self {
            scoped_books: Vec::new(),
            chat_history: Vec::new(),
            user_input: String::new(),
            active_anchors: Vec::new(),
            token_budget: 0,
            available_context_tokens: None,
            use_llm_reconstructor: false,
            enable_atomic_closure: true,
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
    pub local_stage_ms: u64,
    pub llm_stage_ms: u64,
    pub diagnostics: Vec<String>,
}

/// Synthesized `<scene_brief>` and its matching turn trace.
#[derive(Debug, Clone)]
pub struct PlannedWorldContextResult {
    pub brief: RenderedSceneBrief,
    pub trace: WorldCompilerTurnTrace,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum CandidateReason {
    ExactKey,
    AmbiguousKey,
    LexicalFts,
    IntentOverlap,
    PprGraph,
    BookSkill,
    ConstantPrior,
}

impl CandidateReason {
    const fn tag(self) -> &'static str {
        match self {
            Self::ExactKey => "EXACT_KEY",
            Self::AmbiguousKey => "AMBIGUOUS_KEY_QUARANTINED",
            Self::LexicalFts => "LEXICAL_FTS",
            Self::IntentOverlap => "INTENT_OVERLAP",
            Self::PprGraph => "PPR_GRAPH",
            Self::BookSkill => "BOOK_SKILL",
            Self::ConstantPrior => "CONSTANT_PRIOR",
        }
    }
}

#[derive(Debug, Clone)]
struct CandidateEval {
    unit: CompiledUnit,
    entry: CompiledEntryRecord,
    source_constant: bool,
    reasons: Vec<CandidateReason>,
    matched_specific_keys: Vec<String>,
    matched_current_user_keys: Vec<String>,
    matched_cont_prev_user_keys: Vec<String>,
    matched_ambiguous_keys: Vec<String>,
    score: f32,
    lexical_evidence: f32,
    ppr_score: f32,
    corroborating_hint_hits: usize,
    multi_facet_converged: bool,
}

impl CandidateEval {
    fn has_reason(&self, target: CandidateReason) -> bool {
        self.reasons.contains(&target)
    }

    fn push_reason(&mut self, reason: CandidateReason) {
        if !self.reasons.contains(&reason) {
            self.reasons.push(reason);
        }
    }

    fn is_quarantined_ambiguous(&self) -> bool {
        self.has_reason(CandidateReason::AmbiguousKey)
            && !self.has_reason(CandidateReason::ExactKey)
    }

    fn is_sensory_skill(&self) -> bool {
        is_sensory_skill_unit(&self.unit)
    }

    fn is_core_book_skill(&self) -> bool {
        is_gameplay_mechanics_unit(&self.unit)
            || is_turn_contract_unit(&self.unit)
            || (self.unit.unit_kind == UnitKind::SkillDirective
                && matches!(
                    self.unit.domain_slot.as_str(),
                    "prose_backbone" | "prose_style"
                ))
    }
}

fn is_sensory_skill_unit(unit: &CompiledUnit) -> bool {
    unit.unit_kind == UnitKind::SkillDirective
        && (unit.domain_slot == "sensory_craft" || unit.facet == "sensory_rule")
}

fn is_turn_contract_unit(unit: &CompiledUnit) -> bool {
    unit.unit_kind == UnitKind::SkillDirective
        && (unit.domain_slot == "turn_contract" || unit.facet == "contract")
}

fn is_pinned_turn_contract(
    unit: &CompiledUnit,
    source_constant: bool,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
) -> bool {
    is_turn_contract_unit(unit)
        && source_constant
        && matches!(
            book_scope_by_name.get(&unit.book_name),
            Some(WorldBookScope::Chat | WorldBookScope::Persona | WorldBookScope::Character)
        )
}

fn is_gameplay_mechanics_unit(unit: &CompiledUnit) -> bool {
    unit.unit_kind == UnitKind::SkillDirective
        && (matches!(
            unit.domain_slot.as_str(),
            "gameplay_mechanics" | "game_mechanics"
        ) || unit.facet == "mechanics")
}

fn matches_cue_at(sentence: &str, byte_idx: usize, cue: &str) -> bool {
    let tail = &sentence[byte_idx..];
    if !tail.starts_with(cue) {
        return false;
    }
    if !cue.is_ascii() {
        return true;
    }
    let left_ok = sentence.as_bytes()[..byte_idx]
        .last()
        .is_none_or(|&b| !(b.is_ascii_alphanumeric() || b == b'_'));
    let right_ok = tail.as_bytes()[cue.len()..]
        .first()
        .is_none_or(|&b| !(b.is_ascii_alphanumeric() || b == b'_'));
    left_ok && right_ok
}

pub(super) fn detect_sensual_scene_intent(user_lower: &str) -> bool {
    if contains_any_cue(user_lower, SENSUAL_SCENE_INTENT_CUES) {
        return true;
    }

    for sentence in user_lower.split(['。', '！', '？', '!', '?', '\n', '；', ';']) {
        if sentence.trim().is_empty() {
            continue;
        }
        // Single-pass O(L) scan building sorted `(char_start, char_end)` spans for both
        // active focus verbs and garment/body nouns (zero repeated prefix char counting).
        let mut verb_spans = Vec::<(usize, usize)>::new();
        let mut noun_spans = Vec::<(usize, usize)>::new();
        for (char_idx, (byte_idx, _)) in sentence.char_indices().enumerate() {
            for &(verb, verb_char_len) in SENSUAL_ACTIVE_FOCUS_VERBS {
                if matches_cue_at(sentence, byte_idx, verb) {
                    verb_spans.push((char_idx, char_idx + verb_char_len));
                    break;
                }
            }
            for &(noun, noun_char_len) in SENSUAL_GARMENT_BODY_NOUNS {
                if matches_cue_at(sentence, byte_idx, noun) {
                    noun_spans.push((char_idx, char_idx + noun_char_len));
                    break;
                }
            }
        }
        if verb_spans.is_empty() || noun_spans.is_empty() {
            continue;
        }

        // Exact O(V + N) two-pointer proximity check on sorted spans:
        // If `v_end <= n_start` and gap > threshold, `verb_spans[vi]` cannot match any
        // subsequent noun (`n'_start >= n_start`), so advancing `vi` is lossless (and
        // symmetrically advancing `ni` when `n_end <= v_start`). Overlapping spans satisfy
        // `gap == 0` and return `true` immediately.
        let mut vi = 0usize;
        let mut ni = 0usize;
        while vi < verb_spans.len() && ni < noun_spans.len() {
            let (v_start, v_end) = verb_spans[vi];
            let (n_start, n_end) = noun_spans[ni];
            let gap = n_start
                .saturating_sub(v_end)
                .max(v_start.saturating_sub(n_end));
            if gap <= SENSUAL_COOCCURRENCE_MAX_CHAR_GAP {
                return true;
            }
            if v_end <= n_start {
                vi += 1;
            } else {
                ni += 1;
            }
        }
    }

    false
}

struct AuthoritativeExclusivityIndex {
    entry_groups: HashMap<EntryKey, Vec<String>>,
    default_sensory_slot_entries: HashSet<EntryKey>,
}

impl AuthoritativeExclusivityIndex {
    fn from_raw_units(
        raw_fg_units: &[CompiledUnit],
        source_by_key: &HashMap<EntryKey, WorldEntry>,
    ) -> Self {
        let mut entry_groups = HashMap::<EntryKey, Vec<String>>::new();
        let mut default_sensory_slot_entries = HashSet::<EntryKey>::new();
        let mut non_default_sensory_slot_entries = HashSet::<EntryKey>::new();

        for unit in raw_fg_units {
            if unit.exclusive_group.is_empty() {
                continue;
            }
            let entry_key = (unit.book_name.clone(), unit.uid);
            let groups = entry_groups.entry(entry_key.clone()).or_default();
            if !groups.contains(&unit.exclusive_group) {
                groups.push(unit.exclusive_group.clone());
            }
            if unit.exclusive_group == DEFAULT_SENSORY_EXCLUSIVE_GROUP {
                let has_no_explicit_group = source_by_key
                    .get(&entry_key)
                    .is_some_and(|src| src.inclusion_group.trim().is_empty());
                if has_no_explicit_group && is_sensory_skill_unit(unit) {
                    default_sensory_slot_entries.insert(entry_key);
                } else {
                    non_default_sensory_slot_entries.insert(entry_key);
                }
            }
        }
        for key in non_default_sensory_slot_entries {
            default_sensory_slot_entries.remove(&key);
        }
        for groups in entry_groups.values_mut() {
            groups.sort();
            groups.dedup();
        }

        Self {
            entry_groups,
            default_sensory_slot_entries,
        }
    }

    fn conflicts(&self, group: &str, winner: &EntryKey, candidate: &EntryKey) -> bool {
        exclusive_group_conflicts(group, winner, candidate, &self.default_sensory_slot_entries)
    }
}

fn exclusive_group_conflicts(
    group: &str,
    winner: &EntryKey,
    candidate: &EntryKey,
    default_sensory_slot_entries: &HashSet<EntryKey>,
) -> bool {
    if group == DEFAULT_SENSORY_EXCLUSIVE_GROUP
        && default_sensory_slot_entries.contains(winner)
        && default_sensory_slot_entries.contains(candidate)
    {
        winner.0 != candidate.0
    } else {
        winner != candidate
    }
}

#[derive(Debug, Default)]
struct ReconstructionPlan {
    selected_world_facts: Vec<String>,
    selected_characters: Vec<String>,
    selected_skills: Vec<String>,
    selected_references: Vec<String>,
    need_verbatim_spans: Vec<String>,
    synthesized_craft_and_rules: Option<String>,
    rejected_false_positives: Vec<(String, String)>,
    reconstructor_rejected_ids: HashSet<String>,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum TurnContinuityMode {
    Normal,
    Continuation,
    TopicPivot,
}

pub(super) fn strip_negated_dismissal_clauses(text: &str) -> (String, bool) {
    let lower = text.to_lowercase();
    if !contains_any_boundary_cue(&lower, DISMISSAL_NEGATION_CUES) {
        return (text.to_string(), false);
    }
    let mut kept = Vec::<&str>::new();
    let mut stripped_any = false;
    for clause in text
        .split(['，', ',', '。', '！', '？', '!', '?', '；', ';', '\n'])
        .map(str::trim)
        .filter(|clause| !clause.is_empty())
    {
        if contains_any_boundary_cue(&clause.to_lowercase(), DISMISSAL_NEGATION_CUES) {
            stripped_any = true;
        } else {
            kept.push(clause);
        }
    }
    if !stripped_any {
        return (text.to_string(), false);
    }
    (kept.join("。"), true)
}

fn is_cjk_punctuation(ch: char) -> bool {
    matches!(
        ch,
        '，' | '。' | '！' | '？' | '；' | '：' | '、' | '…' | '—' | '～' | '·'
            | '（' | '）' | '「' | '」' | '『' | '』' | '《' | '》' | '【' | '】'
            | '“' | '”' | '‘' | '’'
    )
}

fn is_pure_ellipsis_utterance(text: &str) -> bool {
    let compact: String = text.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.is_empty() {
        return false;
    }
    let char_count = compact.chars().count();
    compact.chars().all(|c| matches!(c, '.' | '…' | '。'))
        && (compact.contains('…') || char_count >= 2)
}

fn normalize_minimal_ack(text_lower: &str) -> String {
    let mut out = String::with_capacity(text_lower.len());
    let mut prev_space = true;
    for ch in text_lower.chars() {
        if ch.is_whitespace() || ch.is_ascii_punctuation() || is_cjk_punctuation(ch) {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out.trim().to_string()
}

fn is_continuation_utterance(text: &str, text_lower: &str) -> bool {
    if contains_any_boundary_cue(text_lower, CONTINUATION_ANAPHORA_CUES) {
        return true;
    }
    if is_pure_ellipsis_utterance(text) {
        return true;
    }
    let ack = normalize_minimal_ack(text_lower);
    !ack.is_empty() && MINIMAL_CONTINUATION_ACKS.contains(&ack.as_str())
}

pub(super) fn detect_turn_continuity_mode(req: &PlannedWorldContextRequest) -> TurnContinuityMode {
    if req.chat_history.is_empty() {
        return TurnContinuityMode::Normal;
    }
    let user_lower = req.user_input.to_lowercase();
    if contains_any_boundary_cue(&user_lower, TOPIC_PIVOT_CUES) {
        return TurnContinuityMode::TopicPivot;
    }
    let (active_user, _) = strip_negated_dismissal_clauses(&req.user_input);
    if active_user.trim().is_empty() {
        return TurnContinuityMode::Normal;
    }
    let active_lower = active_user.to_lowercase();
    if is_continuation_utterance(&active_user, &active_lower) {
        TurnContinuityMode::Continuation
    } else {
        TurnContinuityMode::Normal
    }
}

pub(super) fn detect_turn_sensual_intent(
    req: &PlannedWorldContextRequest,
    query_signals: &QuerySignals,
) -> bool {
    if query_signals.turn_mode == TurnContinuityMode::TopicPivot {
        return false;
    }
    let (active_lower, _) = strip_negated_dismissal_clauses(&query_signals.user_lower);
    if detect_sensual_scene_intent(&active_lower) {
        return true;
    }
    if query_signals.turn_mode != TurnContinuityMode::Continuation {
        return false;
    }
    for (_, content) in req
        .chat_history
        .iter()
        .rev()
        .filter(|(role, _)| role.eq_ignore_ascii_case("user"))
        .take(3)
    {
        let prior_lower = content.to_lowercase();
        if contains_any_boundary_cue(&prior_lower, TOPIC_PIVOT_CUES) {
            return false;
        }
        let (prior_active, prior_stripped_any) = strip_negated_dismissal_clauses(content);
        if prior_stripped_any && prior_active.trim().is_empty() {
            return false;
        }
        let prior_active_lower = prior_active.to_lowercase();
        if detect_sensual_scene_intent(&prior_active_lower) {
            return true;
        }
        if prior_active.trim().is_empty()
            || !is_continuation_utterance(&prior_active, &prior_active_lower)
        {
            return false;
        }
    }
    false
}

#[derive(Debug, Clone)]
pub(super) struct QuerySignals {
    pub(super) active_user_text: String,
    pub(super) user_lower: String,
    pub(super) last_user_lower: String,
    pub(super) history_lower: String,
    pub(super) recent_scan_text: String,
    pub(super) recent_scan_lower: String,
    pub(super) turn_mode: TurnContinuityMode,
    pub(super) user_terms: HashSet<String>,
    pub(super) anchor_terms: HashSet<String>,
    pub(super) history_terms: HashSet<String>,
    pub(super) fts_terms: Vec<String>,
    pub(super) fts_query: String,
}

impl WorldCompilerService {
    /// Plans and synthesizes a budgeted `<scene_brief>` for the active turn using:
    /// - Step 0: On-demand zero-config local IR bootstrap for uncompiled books
    /// - Step 1: Rust Local External World Environment `E` (audience filtering, key ambiguity
    ///   quarantine, FTS + CJK/ASCII intent scoring, Personalized PageRank, functional skill protection)
    /// - Step 2: Planned Reconstruction (LLM Reconstructor or deterministic local fallback)
    /// - Step 3: 1-hop RLM atomic verbatim closure + balanced `<scene_brief>` XML synthesis.
    pub async fn plan_world_context(
        &self,
        req: &PlannedWorldContextRequest,
        llm: Option<&dyn WorldCompilerLlmClient>,
    ) -> Result<PlannedWorldContextResult, ApplicationError> {
        let budget =
            resolve_effective_token_budget(req.token_budget, req.available_context_tokens);
        let mut trace = WorldCompilerTurnTrace {
            effective_token_ceiling: budget,
            ..Default::default()
        };
        let book_names = ordered_unique_book_names(&req.scoped_books);
        if book_names.is_empty() {
            return Ok(PlannedWorldContextResult {
                brief: RenderedSceneBrief {
                    text: String::new(),
                    estimated_tokens: 0,
                    included_unit_ids: Vec::new(),
                    dropped_unit_ids: Vec::new(),
                    degraded_to_compact_ids: Vec::new(),
                    degraded_to_pointer_ids: Vec::new(),
                },
                trace,
            });
        }
        let book_scope_by_name = build_book_scope_by_name(&req.scoped_books);

        // Step 0: Online IR freshness verification and fast local auto-refresh for any
        // uncompiled, revision-drifted, added/deleted, or metadata/content-mutated book.
        let initial_compiled = self
            .world_compiler_repository
            .list_compiled_entries(&book_names)
            .await?;
        let initial_units = self
            .world_compiler_repository
            .list_compiled_units(&book_names)
            .await?;
        let initial_manifests = self
            .world_compiler_repository
            .list_book_manifests(&book_names)
            .await?;
        let initial_source_entries = self
            .world_info_repository
            .list_entries_for_books(&book_names)
            .await?;

        let mut initial_compiled_by_book = HashMap::<&str, HashMap<i64, &CompiledEntryRecord>>::new();
        for rec in &initial_compiled {
            initial_compiled_by_book
                .entry(rec.book_name.as_str())
                .or_default()
                .insert(rec.uid, rec);
        }
        let mut initial_units_by_key = HashMap::<(&str, i64), Vec<CompiledUnit>>::new();
        for unit in &initial_units {
            initial_units_by_key
                .entry((unit.book_name.as_str(), unit.uid))
                .or_default()
                .push(unit.clone());
        }
        let initial_manifests_by_book: HashMap<&str, &CompiledBookManifest> = initial_manifests
            .iter()
            .map(|m| (m.book_name.as_str(), m))
            .collect();
        let mut initial_sources_by_book = HashMap::<&str, Vec<&WorldEntry>>::new();
        for entry in &initial_source_entries {
            initial_sources_by_book
                .entry(entry.book_name.as_str())
                .or_default()
                .push(entry);
        }

        let mut stale_books = Vec::<String>::new();
        let mut live_book_names = HashSet::<String>::new();
        for book_name in &book_names {
            let meta = self
                .world_info_repository
                .get_world_book_meta(book_name)
                .await?;
            let live_sources = initial_sources_by_book
                .get(book_name.as_str())
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            if meta.is_some() || !live_sources.is_empty() {
                live_book_names.insert(book_name.clone());
            }
            let compiled_map = initial_compiled_by_book.get(book_name.as_str());
            let compiled_count = compiled_map.map_or(0, HashMap::len);
            let has_compiled_units = initial_units_by_key
                .keys()
                .any(|(b, _)| *b == book_name.as_str());
            let stored_manifest = initial_manifests_by_book.get(book_name.as_str()).copied();

            let is_deleted_book_with_orphans = meta.is_none()
                && live_sources.is_empty()
                && (compiled_count > 0 || has_compiled_units || stored_manifest.is_some());

            let manifest_drifted = meta.as_ref().is_some_and(|book_meta| {
                stored_manifest.is_none_or(|m| m.book_revision != book_meta.revision)
            }) || (!live_sources.is_empty() && stored_manifest.is_none());

            let is_stale = is_deleted_book_with_orphans
                || (!(live_sources.is_empty() && compiled_count == 0)
                    && (compiled_count != live_sources.len()
                        || manifest_drifted
                        || live_sources.iter().any(|src| {
                            let Some(rec) = compiled_map.and_then(|m| m.get(&src.uid)) else {
                                return true;
                            };
                            let units_for_uid = initial_units_by_key
                                .get(&(book_name.as_str(), src.uid))
                                .map(Vec::as_slice)
                                .unwrap_or(&[]);
                            !is_entry_ir_fresh(src, rec, units_for_uid)
                        })));

            if is_stale {
                stale_books.push(book_name.clone());
            }
        }

        let (compiled_entries, compiled_units, manifests, source_entries) =
            if !stale_books.is_empty() {
                let compile_report = self
                    .compile_books(&stale_books, &CompileBooksOptions::default(), None)
                    .await?;
                trace.diagnostics.extend(compile_report.diagnostics);

                let refreshed_entries = self
                    .world_compiler_repository
                    .list_compiled_entries(&book_names)
                    .await?;
                let refreshed_units = self
                    .world_compiler_repository
                    .list_compiled_units(&book_names)
                    .await?;
                let refreshed_manifests = self
                    .world_compiler_repository
                    .list_book_manifests(&book_names)
                    .await?;
                let refreshed_sources = self
                    .world_info_repository
                    .list_entries_for_books(&book_names)
                    .await?;
                (
                    refreshed_entries,
                    refreshed_units,
                    refreshed_manifests,
                    refreshed_sources,
                )
            } else {
                (
                    initial_compiled,
                    initial_units,
                    initial_manifests,
                    initial_source_entries,
                )
            };

        // Defense in depth: ensure ONLY live source books can ever enter the Reconstructor's
        // `BOOKS` prompt even if a manifest row lingered concurrently.
        for entry in &source_entries {
            live_book_names.insert(entry.book_name.clone());
        }
        let manifests: Vec<CompiledBookManifest> = manifests
            .into_iter()
            .filter(|m| live_book_names.contains(&m.book_name))
            .collect();

        // Step 1: Rust Local External World Environment E (<10ms).
        let local_start = Instant::now();

        let compiled_triples = self
            .world_compiler_repository
            .list_compiled_triples(&book_names)
            .await?;

        trace.total_source_entries = source_entries.len().max(compiled_entries.len());

        // Map all live source entries first for defense-in-depth existence, live audience,
        // and content SHA-256 verification.
        let live_source_by_key: HashMap<(String, i64), WorldEntry> = source_entries
            .into_iter()
            .map(|e| ((e.book_name.clone(), e.uid), e))
            .collect();

        let mut fg_entries = HashMap::<(String, i64), CompiledEntryRecord>::new();
        for rec in compiled_entries {
            let key = (rec.book_name.clone(), rec.uid);
            let Some(source) = live_source_by_key.get(&key) else {
                continue;
            };
            let (live_role, live_audience, live_guarded) = detect_entry_role_and_audience(source);
            match live_audience {
                EntryAudience::BackgroundUpdaterOnly => {
                    trace.filtered_background_only_count += 1;
                }
                EntryAudience::SystemOnly => {
                    trace.filtered_system_only_count += 1;
                }
                EntryAudience::Foreground => {
                    if let Some(ref reason) = live_guarded {
                        trace
                            .blocked_guarded_predicates
                            .push(format!("{}#{}: {reason}", rec.book_name, rec.uid));
                    } else if live_role == EntrySemanticRole::AssetComponent {
                        trace.filtered_system_only_count += 1;
                    } else if rec.content_sha256 != effective_entry_sha256(source) {
                        trace.diagnostics.push(format!(
                            "planner stale_entry_hash_rejected: {}#{}",
                            rec.book_name, rec.uid
                        ));
                    } else {
                        fg_entries.insert(key, rec);
                    }
                }
            }
        }

        let source_by_key: HashMap<(String, i64), WorldEntry> = live_source_by_key
            .into_iter()
            .filter(|(k, _)| fg_entries.contains_key(k))
            .collect();

        let raw_fg_units: Vec<CompiledUnit> = compiled_units
            .into_iter()
            .filter(|u| {
                let key = (u.book_name.clone(), u.uid);
                source_by_key
                    .get(&key)
                    .is_some_and(|src| u.content_sha256 == effective_entry_sha256(src))
            })
            .collect();

        if raw_fg_units.is_empty() {
            trace.local_stage_ms = local_start.elapsed().as_millis() as u64;
            return Ok(PlannedWorldContextResult {
                brief: RenderedSceneBrief {
                    text: String::new(),
                    estimated_tokens: 0,
                    included_unit_ids: Vec::new(),
                    dropped_unit_ids: Vec::new(),
                    degraded_to_compact_ids: Vec::new(),
                    degraded_to_pointer_ids: Vec::new(),
                },
                trace,
            });
        }

        // Authoritative full-corpus `(book_name, uid)` -> distinct non-empty `exclusive_group`s
        // and implicit default `skill:sensory_craft` entry set built BEFORE coarse prefilter or
        // skill dedup so entry-level atomic exclusivity sees every sibling consistently at any
        // scale and never relaxes user-explicit `inclusion_group = "skill:sensory_craft"`.
        let exclusivity_index =
            AuthoritativeExclusivityIndex::from_raw_units(&raw_fg_units, &source_by_key);

        let query_signals = build_query_signals(req);
        let (corpus_df, total_fg_entries) = build_foreground_key_df(source_by_key.values());
        let is_sensual_turn = detect_turn_sensual_intent(req, &query_signals);

        // Run FTS5 / short-query search across compiled units using scoped IDF ranking.
        let mut fts_scores = HashMap::<String, f32>::new();
        let mut fts_ordered_ids = Vec::<String>::new();
        if !query_signals.fts_query.is_empty() {
            match self
                .world_compiler_repository
                .search_units_fts(&query_signals.fts_query, &book_names, FTS_SEARCH_LIMIT)
                .await
            {
                Ok(hits) => {
                    for (rank_idx, hit) in hits.into_iter().enumerate() {
                        let order_score = (1.25 - (rank_idx as f32 * 0.015)).max(0.30);
                        let idf_rank = if hit.rank.is_finite() {
                            hit.rank.clamp(0.0, 4.0)
                        } else {
                            0.0
                        };
                        let idf_bonus = (idf_rank * 0.45).min(1.65);
                        let score = (order_score + idf_bonus).min(2.8);
                        if !fts_scores.contains_key(&hit.unit.unit_id) {
                            fts_ordered_ids.push(hit.unit.unit_id.clone());
                        }
                        fts_scores
                            .entry(hit.unit.unit_id)
                            .and_modify(|s| *s = s.max(score))
                            .or_insert(score);
                    }
                }
                Err(err) => {
                    let safe_err = sanitize_error_for_log(&ApplicationError::from(err));
                    trace
                        .diagnostics
                        .push(format!("planner fts_search_error: {safe_err}"));
                }
            }
        }

        // Two-stage retrieval:
        // - Small/medium books (`<= 250` units): preserve full-corpus dedup, scoring, and PPR.
        // - Large books (`> 250` units): Coarse Prefilter -> bounded runtime dedup -> local fine
        //   scoring -> local subgraph PPR, eliminating O(N^2) dedup and full-corpus scan stalls.
        let use_coarse_prefilter = raw_fg_units.len() > COARSE_PREFILTER_UNIT_THRESHOLD;
        let mut raw_units_by_entry = HashMap::<(String, i64), Vec<usize>>::new();

        let (
            active_units,
            entry_specific_keys,
            entry_ambiguous_keys,
            local_ppr_triples,
        ) = if !use_coarse_prefilter {
            // Dynamic runtime deduplication across scoped books for non-mechanics skill directives,
            // while keeping `gameplay_mechanics` units completely exempt from fuzzy collapsing.
            let fg_units = dedup_non_mechanics_units(raw_fg_units.clone());
            let (entry_specific_keys, entry_ambiguous_keys) = match_foreground_entry_keys(
                &fg_units,
                &fg_entries,
                &source_by_key,
                &corpus_df,
                total_fg_entries,
                &query_signals,
                is_sensual_turn,
                &mut trace.ambiguous_quarantined_refs,
            );

            let surviving_unit_ids: HashSet<&str> =
                fg_units.iter().map(|u| u.unit_id.as_str()).collect();
            let fg_triples: Vec<CompiledTriple> = compiled_triples
                .into_iter()
                .filter(|t| {
                    fg_entries.contains_key(&(t.book_name.clone(), t.uid))
                        && surviving_unit_ids.contains(t.unit_id.as_str())
                })
                .collect();

            (
                fg_units,
                entry_specific_keys,
                entry_ambiguous_keys,
                fg_triples,
            )
        } else {
            let (entry_specific_keys, entry_ambiguous_keys) = match_foreground_entry_keys(
                &raw_fg_units,
                &fg_entries,
                &source_by_key,
                &corpus_df,
                total_fg_entries,
                &query_signals,
                is_sensual_turn,
                &mut trace.ambiguous_quarantined_refs,
            );

            for (idx, unit) in raw_fg_units.iter().enumerate() {
                raw_units_by_entry
                    .entry((unit.book_name.clone(), unit.uid))
                    .or_default()
                    .push(idx);
            }
            for indices in raw_units_by_entry.values_mut() {
                indices.sort_by(|&a, &b| {
                    raw_fg_units[a]
                        .byte_start
                        .cmp(&raw_fg_units[b].byte_start)
                        .then_with(|| raw_fg_units[a].unit_id.cmp(&raw_fg_units[b].unit_id))
                });
            }

            let (coarse_units, seed_matched_triple_indices) = select_coarse_prefilter_units(
                &raw_fg_units,
                &raw_units_by_entry,
                &fg_entries,
                &source_by_key,
                &book_scope_by_name,
                &compiled_triples,
                &entry_specific_keys,
                &entry_ambiguous_keys,
                &fts_scores,
                &fts_ordered_ids,
                &req.active_anchors,
                &query_signals,
                is_sensual_turn,
            );

            // Bounded runtime skill dedup on the coarse pool only (<= ~300 units -> <1ms).
            let active_units = dedup_non_mechanics_units(coarse_units);
            let active_unit_ids: HashSet<&str> =
                active_units.iter().map(|u| u.unit_id.as_str()).collect();

            // Local subgraph PPR triples: triples attached to active units + bridge triples
            // touching seed entities (avoids feeding tens of thousands of unrelated triples).
            let mut local_ppr_triples = Vec::<CompiledTriple>::new();
            let mut added_triple_indices = HashSet::<usize>::new();
            for (idx, triple) in compiled_triples.iter().enumerate() {
                if local_ppr_triples.len() >= LOCAL_PPR_MAX_ACTIVE_TRIPLES {
                    break;
                }
                if active_unit_ids.contains(triple.unit_id.as_str())
                    && added_triple_indices.insert(idx)
                {
                    local_ppr_triples.push(triple.clone());
                }
            }
            let mut bridge_added = 0usize;
            for idx in seed_matched_triple_indices {
                if bridge_added >= LOCAL_PPR_MAX_BRIDGE_TRIPLES {
                    break;
                }
                if added_triple_indices.insert(idx) {
                    local_ppr_triples.push(compiled_triples[idx].clone());
                    bridge_added += 1;
                }
            }

            (
                active_units,
                entry_specific_keys,
                entry_ambiguous_keys,
                local_ppr_triples,
            )
        };

        if active_units.is_empty() {
            trace.local_stage_ms = local_start.elapsed().as_millis() as u64;
            return Ok(PlannedWorldContextResult {
                brief: RenderedSceneBrief {
                    text: String::new(),
                    estimated_tokens: 0,
                    included_unit_ids: Vec::new(),
                    dropped_unit_ids: Vec::new(),
                    degraded_to_compact_ids: Vec::new(),
                    degraded_to_pointer_ids: Vec::new(),
                },
                trace,
            });
        }

        // Build active-corpus entry-level query-term IDF weights (<0.2ms on bounded active pool)
        // so ubiquitous boilerplate terms (e.g. "罗德岛", "生日", "代号") cannot drown out rare
        // discriminating clues during semantic overlap and multi-facet convergence scoring.
        let active_term_idf = build_active_corpus_term_idf(
            &active_units,
            &fg_entries,
            &query_signals,
        );

        // Build per-unit CandidateEval with lexical/intent/disambiguation scoring.
        let mut candidates_by_id =
            HashMap::<String, CandidateEval>::with_capacity(active_units.len());
        let mut unit_ids_by_entry = HashMap::<(String, i64), Vec<String>>::new();

        for unit in &active_units {
            let entry_key = (unit.book_name.clone(), unit.uid);
            unit_ids_by_entry
                .entry(entry_key.clone())
                .or_default()
                .push(unit.unit_id.clone());

            let eval = evaluate_unit_candidate(
                unit,
                &fg_entries[&entry_key],
                source_by_key.get(&entry_key).is_some_and(|e| e.constant),
                &entry_specific_keys,
                &entry_ambiguous_keys,
                &fts_scores,
                &query_signals,
                &active_term_idf,
                is_sensual_turn,
            );
            candidates_by_id.insert(unit.unit_id.clone(), eval);
        }

        // Keep sibling unit lists deterministically sorted by `(byte_start, unit_id)`.
        for sibling_ids in unit_ids_by_entry.values_mut() {
            sibling_ids.sort_by(|a, b| {
                let a_start = candidates_by_id.get(a).map_or(usize::MAX, |c| c.unit.byte_start);
                let b_start = candidates_by_id.get(b).map_or(usize::MAX, |c| c.unit.byte_start);
                a_start.cmp(&b_start).then_with(|| a.cmp(b))
            });
        }

        // Entry-level multi-facet evidence convergence: aggregate scattered clues across
        // distinct facets of the same entity and co-promote its `core` card before PPR/slate.
        apply_multi_facet_entry_convergence(
            &mut candidates_by_id,
            &unit_ids_by_entry,
            &query_signals,
            &active_term_idf,
        );

        // Personalized PageRank (PPR) over compiled triples + unit/intent graph.
        let (ppr_edges, graph_entities) = build_ppr_graph(
            &local_ppr_triples,
            &active_units,
            &fg_entries,
            &source_by_key,
        );
        let ppr_seeds = build_ppr_seeds(
            &candidates_by_id,
            &graph_entities,
            &req.active_anchors,
            &query_signals,
        );

        if !ppr_edges.is_empty() && !ppr_seeds.is_empty() {
            let ppr_results = run_personalized_pagerank(
                &ppr_edges,
                &ppr_seeds,
                &PprConfig {
                    damping: 0.85,
                    iterations: 20,
                    top_k: 40,
                },
            );

            for (node_id, rank) in ppr_results {
                let Some(unit_id) = node_id.strip_prefix("u:") else {
                    continue;
                };
                let Some(eval) = candidates_by_id.get_mut(unit_id) else {
                    continue;
                };
                if rank < 0.015 {
                    continue;
                }
                eval.ppr_score = rank;
                let was_strong_direct = eval.has_reason(CandidateReason::ExactKey)
                    || eval.lexical_evidence >= 1.5;
                eval.score += (rank * 8.0).min(2.4);
                if !was_strong_direct {
                    eval.push_reason(CandidateReason::PprGraph);
                    trace.ppr_promoted_units.push(unit_id.to_string());
                }
            }
        }

        // Assemble bounded Candidate Slate (<= 26 units) with per-entry diversity caps,
        // guaranteed pinned turn_contract & gameplay_mechanics visibility, and sensory cap.
        let candidate_slate = assemble_candidate_slate(
            &candidates_by_id,
            &book_scope_by_name,
            is_sensual_turn,
            query_signals.turn_mode,
        );
        trace.candidate_unit_count = candidate_slate.len();
        trace.local_stage_ms = local_start.elapsed().as_millis() as u64;

        // Step 2: Planned Reconstruction (LLM Reconstructor or Pure-Local Deterministic Mode).
        let mut plan = if req.use_llm_reconstructor
            && let Some(client) = llm
            && !candidate_slate.is_empty()
        {
            let llm_start = Instant::now();
            let llm_req = build_reconstructor_llm_request(req, &manifests, &candidate_slate);
            let outcome = match client.complete(llm_req).await {
                Ok(resp) => {
                    trace.reconstructor_prompt_tokens = resp.prompt_tokens;
                    trace.reconstructor_completion_tokens = resp.completion_tokens;
                    parse_reconstructor_plan(
                        &resp.text,
                        resp.completion_tokens,
                        &candidate_slate,
                        &mut trace.diagnostics,
                    )
                }
                Err(err) => {
                    let safe_err = sanitize_error_for_log(&err);
                    trace.diagnostics.push(format!(
                        "planner llm_reconstructor_error: {safe_err}; fell back to local planner"
                    ));
                    None
                }
            };
            trace.llm_stage_ms = llm_start.elapsed().as_millis() as u64;

            outcome.unwrap_or_else(|| {
                plan_deterministically(&candidate_slate, is_sensual_turn, query_signals.turn_mode)
            })
        } else {
            plan_deterministically(&candidate_slate, is_sensual_turn, query_signals.turn_mode)
        };

        // On large books using the coarse prefilter, hydrate missing sibling `gameplay_mechanics`
        // units (and compressed non-skill siblings on detail questions) for entries selected in
        // `plan`, so atomic rule closure and post-closure exclusivity see the full entry intact.
        if use_coarse_prefilter {
            hydrate_selected_entry_siblings(
                &plan,
                &raw_fg_units,
                &raw_units_by_entry,
                &fg_entries,
                &source_by_key,
                &entry_specific_keys,
                &entry_ambiguous_keys,
                &fts_scores,
                &query_signals,
                &active_term_idf,
                is_sensual_turn,
                &mut candidates_by_id,
                &mut unit_ids_by_entry,
            );
        }

        // Unified Rust admission gate across BOTH LLM and local planner paths in exact order:
        // (a) canonical semantic slot routing, (a.5) safe promotion of admissible verbatim spans,
        // (b) AmbiguousKey quarantine & sensory spam filtering, (b.1) scope-gated non-Global
        // `turn_contract` auto-pinning, (b.2) same-book sensory charter co-admission,
        // (b.3) character `core` unit co-pairing, (c) gameplay_mechanics atomic closure,
        // (d) post-closure atomic-group-aware cross-slot exclusivity (single unified pass so
        // losing mechanics entries never poison unrelated exclusive_groups), and (e) strict
        // filtering of `need_verbatim_spans` to final admitted sets.
        let (explicitly_selected_ids, auto_co_paired_core_ids) = enforce_plan_admission_invariants(
            &mut plan,
            &candidates_by_id,
            &unit_ids_by_entry,
            &exclusivity_index,
            &book_scope_by_name,
            is_sensual_turn,
            query_signals.turn_mode,
            &mut trace.diagnostics,
        );

        // Step 3: 1-Hop RLM Atomic Closure Execution.
        let mut verbatim_texts = HashMap::<String, String>::new();
        if req.enable_atomic_closure {
            let mut verbatim_targets = dedup_preserve_order(
                std::mem::take(&mut plan.need_verbatim_spans),
                MAX_VERBATIM_SPANS,
            );

            // Single canonical rejection gate shared across ALL verbatim paths so no
            // Reconstructor-rejected or policy-rejected unit can ever be fetched raw.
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

            // Auto-schedule compressed selected turn_contract and gameplay_mechanics units for
            // verbatim extraction even on non-detail questions so exact format templates, status
            // bars, prohibitions, items, oaths, and durations survive. Prioritize pinned
            // non-Global turn contracts first, followed by core/first units (`u00`) and
            // highest-scoring explicitly matched units.
            let remaining_verbatim_slots = MAX_VERBATIM_SPANS.saturating_sub(verbatim_targets.len());
            if remaining_verbatim_slots > 0 {
                let mut rule_verbatim_candidates =
                    Vec::<(bool, bool, bool, f32, usize, usize, String)>::new();
                for (orig_idx, unit_id) in plan.selected_skills.iter().enumerate() {
                    if rejected_verbatim_ids.contains(unit_id.as_str()) {
                        continue;
                    }
                    if let Some(cand) = candidates_by_id.get(unit_id)
                        && (is_turn_contract_unit(&cand.unit)
                            || is_gameplay_mechanics_unit(&cand.unit))
                        && is_compressed_mechanics_unit(&cand.unit)
                        && !verbatim_targets.contains(unit_id)
                    {
                        let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
                        let is_pinned_contract = is_pinned_turn_contract(
                            &cand.unit,
                            cand.source_constant,
                            &book_scope_by_name,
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
                                &candidates_by_id,
                                &unit_ids_by_entry,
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
                rule_verbatim_candidates.sort_by(|a, b| {
                    b.0.cmp(&a.0)
                        .then_with(|| b.1.cmp(&a.1))
                        .then_with(|| b.2.cmp(&a.2))
                        .then_with(|| b.3.total_cmp(&a.3))
                        .then_with(|| a.4.cmp(&b.4))
                        .then_with(|| a.5.cmp(&b.5))
                });
                rule_verbatim_candidates.truncate(remaining_verbatim_slots);
                // Preserve ascending document / `selected_skills` order among chosen picks.
                rule_verbatim_candidates.sort_by_key(|item| item.5);
                for (_, _, _, _, _, _, unit_id) in rule_verbatim_candidates {
                    verbatim_targets.push(unit_id);
                }
            }

            // Deterministic safety net for concrete detail questions when compact_text was compressed.
            let mut promoted_sibling_ids = Vec::<String>::new();
            if is_verbatim_detail_question(&query_signals.user_lower)
                && verbatim_targets.len() < MAX_VERBATIM_SPANS
            {
                let (selected_picks, sibling_picks) = pick_deterministic_verbatim_targets(
                    &plan,
                    &candidates_by_id,
                    &unit_ids_by_entry,
                    &exclusivity_index,
                    &query_signals,
                    &verbatim_targets,
                    &auto_co_paired_core_ids,
                    &rejected_verbatim_ids,
                    is_sensual_turn,
                );
                for pick in selected_picks {
                    if verbatim_targets.len() >= MAX_VERBATIM_SPANS {
                        break;
                    }
                    if !verbatim_targets.contains(&pick) {
                        verbatim_targets.push(pick);
                    }
                }
                for pick in sibling_picks {
                    if verbatim_targets.len() >= MAX_VERBATIM_SPANS {
                        break;
                    }
                    if !verbatim_targets.contains(&pick) {
                        verbatim_targets.push(pick.clone());
                        promoted_sibling_ids.push(pick);
                    }
                }
            }

            verbatim_targets.retain(|uid| !rejected_verbatim_ids.contains(uid.as_str()));

            let mut entry_cache = HashMap::<(String, i64), Option<WorldEntry>>::new();
            for unit_id in verbatim_targets {
                let Some(eval) = candidates_by_id.get(&unit_id) else {
                    continue;
                };
                let key = (eval.unit.book_name.clone(), eval.unit.uid);
                let raw_entry = if let Some(cached) = entry_cache.get(&key) {
                    cached.clone()
                } else {
                    let fetched = self
                        .world_info_repository
                        .get_entry(&key.0, key.1)
                        .await?;
                    entry_cache.insert(key, fetched.clone());
                    fetched
                };

                if let Some(entry) = raw_entry {
                    let live_sha = effective_entry_sha256(&entry);
                    let raw_sha = sha256_hex(&entry.content);
                    let (live_role, live_audience, live_guarded) =
                        detect_entry_role_and_audience(&entry);
                    let is_valid_live = live_sha == eval.unit.content_sha256
                        && raw_sha == eval.unit.content_sha256
                        && live_audience == EntryAudience::Foreground
                        && live_role != EntrySemanticRole::AssetComponent
                        && live_guarded.is_none();

                    if !is_valid_live {
                        trace.diagnostics.push(format!(
                            "planner verbatim_hash_mismatch_rejected: {}",
                            eval.unit.unit_id
                        ));
                    } else if let Some(slice) = eval.unit.source_span().extract_slice(&entry.content)
                    {
                        let trimmed = slice.trim();
                        if !trimmed.is_empty() {
                            let bounded =
                                truncate_to_token_budget(trimmed, MAX_VERBATIM_SPAN_TOKENS);
                            verbatim_texts.insert(unit_id.clone(), bounded);
                            trace.verbatim_spans_fetched.push(unit_id);
                        }
                    }
                }
            }

            // Explicitly promote validated verbatim-fetched siblings into their matching
            // `plan.selected_*` vector BEFORE building brief sections (no hidden backdoors).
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
                if !verbatim_texts.contains_key(&sib_id) || !already_selected.insert(sib_id.clone())
                {
                    continue;
                }
                if let Some(cand) = candidates_by_id.get(&sib_id) {
                    match cand.unit.unit_kind {
                        UnitKind::SkillDirective => plan.selected_skills.push(sib_id),
                        UnitKind::ReferenceFact => plan.selected_references.push(sib_id),
                        UnitKind::EntityFacet if is_character_unit(cand) => {
                            plan.selected_characters.push(sib_id);
                        }
                        UnitKind::EntityFacet => plan.selected_world_facts.push(sib_id),
                    }
                    promoted_any_sibling = true;
                }
            }

            // Defense-in-depth: re-verify the single unified exclusivity invariant after
            // sibling promotion before rendering `<scene_brief>`, and reconcile verbatim state.
            if promoted_any_sibling {
                enforce_post_closure_atomic_exclusivity(
                    &mut plan,
                    &candidates_by_id,
                    &unit_ids_by_entry,
                    &exclusivity_index,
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
                trace
                    .verbatim_spans_fetched
                    .retain(|uid| final_admitted.contains(uid.as_str()));
            }
        }

        // Record rejected false positives in turn trace.
        trace
            .rejected_false_positives
            .extend(std::mem::take(&mut plan.rejected_false_positives));

        // Assemble PlannedBriefSections and synthesize ONE budgeted `<scene_brief>`.
        let sections = build_planned_brief_sections(
            &plan,
            &candidates_by_id,
            &unit_ids_by_entry,
            &explicitly_selected_ids,
            &verbatim_texts,
        );
        let brief = render_scene_brief(&sections, budget);
        trace.brief_tokens = brief.estimated_tokens;
        trace.effective_token_ceiling = budget;
        trace.degraded_to_compact_count = brief.degraded_to_compact_ids.len();
        trace.degraded_to_pointer_count = brief.degraded_to_pointer_ids.len();

        Ok(PlannedWorldContextResult { brief, trace })
    }
}

pub(super) fn resolve_effective_token_budget(
    token_budget: usize,
    available_context_tokens: Option<usize>,
) -> usize {
    if token_budget > 0 {
        token_budget
    } else if let Some(avail) = available_context_tokens {
        (avail.saturating_mul(ELASTIC_CEILING_CONTEXT_RATIO_PCT) / 100)
            .clamp(ELASTIC_CEILING_MIN_TOKENS, ELASTIC_CEILING_MAX_TOKENS)
    } else {
        DEFAULT_ELASTIC_SAFETY_CEILING
    }
}

fn scope_priority(scope: WorldBookScope) -> u8 {
    match scope {
        WorldBookScope::Chat => 0,
        WorldBookScope::Persona => 1,
        WorldBookScope::Character => 2,
        WorldBookScope::Global => 3,
    }
}

fn book_scope_priority(
    book_name: &str,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
) -> u8 {
    book_scope_by_name
        .get(book_name)
        .map_or(u8::MAX, |scope| scope_priority(*scope))
}

fn build_book_scope_by_name(
    scoped_books: &[(WorldBookScope, String)],
) -> HashMap<String, WorldBookScope> {
    let mut out = HashMap::<String, WorldBookScope>::new();
    for (scope, name) in scoped_books {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        out.entry(trimmed.to_string())
            .and_modify(|existing| {
                if scope_priority(*scope) < scope_priority(*existing) {
                    *existing = *scope;
                }
            })
            .or_insert(*scope);
    }
    out
}

fn ordered_unique_book_names(scoped_books: &[(WorldBookScope, String)]) -> Vec<String> {
    let mut ranked: Vec<(u8, usize, &str)> = scoped_books
        .iter()
        .enumerate()
        .filter_map(|(idx, (scope, name))| {
            let trimmed = name.trim();
            if trimmed.is_empty() {
                return None;
            }
            Some((scope_priority(*scope), idx, trimmed))
        })
        .collect();
    ranked.sort_by_key(|&(priority, idx, _)| (priority, idx));

    let mut seen = HashSet::<String>::new();
    let mut out = Vec::new();
    for (_, _, name) in ranked {
        if seen.insert(name.to_string()) {
            out.push(name.to_string());
        }
    }
    out
}

pub(super) fn build_query_signals(req: &PlannedWorldContextRequest) -> QuerySignals {
    let turn_mode = detect_turn_continuity_mode(req);
    let (stripped_user, user_stripped_any) = strip_negated_dismissal_clauses(&req.user_input);
    let active_user_text = if user_stripped_any {
        stripped_user
    } else {
        req.user_input.clone()
    };
    let is_pure_dismissal_turn = user_stripped_any && active_user_text.trim().is_empty();

    let mut last_user = String::new();
    let mut last_assistant = String::new();
    let mut seen_last_user = false;
    let mut seen_last_assistant = false;
    let mut recent_history_chunks = Vec::<String>::with_capacity(4);
    if turn_mode != TurnContinuityMode::TopicPivot && !is_pure_dismissal_turn {
        for (role, content) in req.chat_history.iter().rev() {
            if role.eq_ignore_ascii_case("user") {
                let raw_lower = content.to_lowercase();
                let is_pivot = contains_any_boundary_cue(&raw_lower, TOPIC_PIVOT_CUES);
                let (stripped, prior_stripped_any) = strip_negated_dismissal_clauses(content);
                let is_pure_dismissal = prior_stripped_any && stripped.trim().is_empty();
                let sanitized = if prior_stripped_any {
                    stripped
                } else {
                    content.clone()
                };
                if !seen_last_user {
                    last_user = sanitized.clone();
                    seen_last_user = true;
                }
                if recent_history_chunks.len() < 4 && !sanitized.trim().is_empty() {
                    recent_history_chunks.push(sanitized);
                }
                if is_pivot || is_pure_dismissal {
                    break;
                }
            } else {
                if role.eq_ignore_ascii_case("assistant") && !seen_last_assistant {
                    last_assistant = content.clone();
                    seen_last_assistant = true;
                }
                if recent_history_chunks.len() < 4 {
                    recent_history_chunks.push(content.clone());
                }
            }
            if recent_history_chunks.len() >= 4 && seen_last_user && seen_last_assistant {
                break;
            }
        }
    }
    let recent_history_text = recent_history_chunks.join("\n");

    let mut recent_parts = Vec::<&str>::with_capacity(3);
    if !active_user_text.is_empty() {
        recent_parts.push(active_user_text.as_str());
    }
    if !last_user.is_empty() {
        recent_parts.push(last_user.as_str());
    }
    if !last_assistant.is_empty() {
        recent_parts.push(last_assistant.as_str());
    }
    let recent_scan_text = recent_parts.join("\n");

    let quoted_phrases = extract_quoted_phrases(&active_user_text);
    let mut user_terms = extract_meaningful_terms(&active_user_text);
    for phrase in &quoted_phrases {
        let lower = phrase.to_lowercase();
        if lower.chars().count() >= 2 {
            user_terms.insert(lower);
        }
    }

    let mut anchor_terms = HashSet::new();
    for anchor in &req.active_anchors {
        let trimmed = anchor.trim();
        if trimmed.chars().count() >= 2 {
            anchor_terms.insert(trimmed.to_lowercase());
            anchor_terms.extend(extract_meaningful_terms(trimmed));
        }
    }
    let history_terms = extract_meaningful_terms(&recent_history_text);

    // High-precision FTS query builder (up to 18 terms):
    // 1. Quoted / bracketed exact phrases (2..=24 chars)
    // 2. Active anchors (len >= 2)
    // 3. 3..=6 char CJK content chunks, ASCII words, and non-stopword 3-grams from >=4 chunks
    // 4. Up to 6 distinct 2-char CJK content words (intact 2-char chunks + edge 2-grams)
    let mut fts_terms =
        build_prioritized_fts_terms(&active_user_text, &quoted_phrases, &req.active_anchors);
    let user_non_ws_chars = active_user_text
        .chars()
        .filter(|c| !c.is_whitespace())
        .count();
    if turn_mode == TurnContinuityMode::Continuation {
        let mut priority_prefix_seen = HashSet::<String>::new();
        for phrase in &quoted_phrases {
            priority_prefix_seen.insert(phrase.to_lowercase());
        }
        for anchor in &req.active_anchors {
            let trimmed = anchor.trim();
            if trimmed.chars().count() >= 2 {
                priority_prefix_seen.insert(trimmed.to_lowercase());
            }
        }
        let priority_prefix_len = priority_prefix_seen.len();

        let has_prev_user = !last_user.trim().is_empty();
        let has_prev_assistant = !last_assistant.trim().is_empty();
        let prev_reserve = if has_prev_user || has_prev_assistant {
            CONTINUATION_PREV_USER_RESERVED_TERMS
        } else {
            0
        };
        let max_user_head = MAX_FTS_QUERY_TERMS.saturating_sub(prev_reserve);
        let user_head_len = (priority_prefix_len + CONTINUATION_USER_HEAD_BASE_TERMS)
            .min(max_user_head)
            .min(fts_terms.len());

        let mut user_iter = fts_terms.into_iter();
        let mut merged = Vec::<String>::with_capacity(MAX_FTS_QUERY_TERMS);
        let mut seen_lower = HashSet::<String>::new();
        for term in user_iter.by_ref().take(user_head_len) {
            if merged.len() >= MAX_FTS_QUERY_TERMS {
                break;
            }
            if seen_lower.insert(term.to_lowercase()) {
                merged.push(term);
            }
        }
        let user_tail: Vec<String> = user_iter.collect();

        // Size `last_user`'s long/short FTS budget to its expected share of the 18-term query so
        // both its 3+ char nouns (e.g. `鹿皮莫卡辛`/`真丝袜`) and its 2-char topic nouns
        // (e.g. `袜底`/`鞋腔`/`银灰`) fit into the reserved continuation window.
        let remaining_after_head = MAX_FTS_QUERY_TERMS.saturating_sub(merged.len());
        let post_reserve = remaining_after_head.saturating_sub(prev_reserve);
        let user_tail_share = user_tail.len().min(post_reserve / 3);
        let prev_target_budget = remaining_after_head
            .saturating_sub(user_tail_share)
            .max(prev_reserve);

        let prev_user_terms = if has_prev_user {
            let prev_quoted = extract_quoted_phrases(&last_user);
            build_prioritized_fts_terms_with_budget(
                &last_user,
                &prev_quoted,
                &[],
                prev_target_budget,
            )
        } else {
            Vec::new()
        };

        // Always reserve up to 6 unique topic terms from `last_user` immediately after
        // `user_head` (trimming tail low-priority `user_input` terms if needed).
        let mut prev_iter = prev_user_terms.into_iter();
        let mut prev_reserved_added = 0usize;
        while prev_reserved_added < CONTINUATION_PREV_USER_RESERVED_TERMS
            && merged.len() < MAX_FTS_QUERY_TERMS
        {
            let Some(term) = prev_iter.next() else {
                break;
            };
            if seen_lower.insert(term.to_lowercase()) {
                merged.push(term);
                prev_reserved_added += 1;
            }
        }

        // If `last_user` was empty or too sparse (e.g. consecutive short `"继续"` turns) to fill
        // the 6 reserved continuation slots, top up from `last_assistant` before low-priority tail.
        let mut assistant_iter: Option<std::vec::IntoIter<String>> = None;
        if prev_reserved_added < CONTINUATION_PREV_USER_RESERVED_TERMS && has_prev_assistant {
            let assist_quoted = extract_quoted_phrases(&last_assistant);
            let assist_budget = CONTINUATION_PREV_USER_RESERVED_TERMS
                .saturating_sub(prev_reserved_added)
                .max(CONTINUATION_PREV_USER_RESERVED_TERMS);
            let iter = build_prioritized_fts_terms_with_budget(
                &last_assistant,
                &assist_quoted,
                &[],
                assist_budget,
            )
            .into_iter();
            let iter_ref = assistant_iter.insert(iter);
            while prev_reserved_added < CONTINUATION_PREV_USER_RESERVED_TERMS
                && merged.len() < MAX_FTS_QUERY_TERMS
            {
                let Some(term) = iter_ref.next() else {
                    break;
                };
                if seen_lower.insert(term.to_lowercase()) {
                    merged.push(term);
                    prev_reserved_added += 1;
                }
            }
        }

        // Interleave remaining `prev_user_terms` (2:1 favored on Continuation) and `user_tail`
        // up to `MAX_FTS_QUERY_TERMS`.
        let mut user_tail_iter = user_tail.into_iter();
        while merged.len() < MAX_FTS_QUERY_TERMS {
            let mut progressed = false;
            for _ in 0..2 {
                if merged.len() >= MAX_FTS_QUERY_TERMS {
                    break;
                }
                for term in prev_iter.by_ref() {
                    if seen_lower.insert(term.to_lowercase()) {
                        merged.push(term);
                        progressed = true;
                        break;
                    }
                }
            }
            if merged.len() >= MAX_FTS_QUERY_TERMS {
                break;
            }
            for term in user_tail_iter.by_ref() {
                if seen_lower.insert(term.to_lowercase()) {
                    merged.push(term);
                    progressed = true;
                    break;
                }
            }
            if !progressed {
                break;
            }
        }

        // If still sparse (`< MAX_FTS_QUERY_TERMS`), fall back to `last_assistant` terms as before.
        if merged.len() < MAX_FTS_QUERY_TERMS
            && (user_non_ws_chars <= 20 || merged.len() < 12)
            && has_prev_assistant
        {
            let iter = assistant_iter.get_or_insert_with(|| {
                let assist_quoted = extract_quoted_phrases(&last_assistant);
                build_prioritized_fts_terms(&last_assistant, &assist_quoted, &[]).into_iter()
            });
            for term in iter {
                if merged.len() >= MAX_FTS_QUERY_TERMS {
                    break;
                }
                if seen_lower.insert(term.to_lowercase()) {
                    merged.push(term);
                }
            }
        }

        fts_terms = merged;
    }
    let fts_query = fts_terms.join(" ");

    let user_lower = active_user_text.to_lowercase();
    QuerySignals {
        active_user_text,
        user_lower,
        last_user_lower: last_user.to_lowercase(),
        history_lower: recent_history_text.to_lowercase(),
        recent_scan_lower: recent_scan_text.to_lowercase(),
        recent_scan_text,
        turn_mode,
        user_terms,
        anchor_terms,
        history_terms,
        fts_terms,
        fts_query,
    }
}

fn extract_quoted_phrases(text: &str) -> Vec<String> {
    const PAIRS: &[(char, char)] = &[
        ('「', '」'),
        ('《', '》'),
        ('“', '”'),
        ('"', '"'),
        ('『', '』'),
        ('【', '】'),
    ];

    let chars: Vec<char> = text.chars().collect();
    let mut phrases = Vec::<String>::new();
    let mut seen = HashSet::<String>::new();
    let mut i = 0usize;

    while i < chars.len() {
        if let Some(&(_, close)) = PAIRS.iter().find(|&&(open, _)| open == chars[i]) {
            let open = chars[i];
            let mut j = i + 1;
            let mut found_close = None;
            while j < chars.len() {
                if chars[j] == close {
                    found_close = Some(j);
                    break;
                }
                // Abort unmatched open bracket if another identical asymmetric opener appears.
                if open != close && chars[j] == open {
                    break;
                }
                j += 1;
            }
            if let Some(end_idx) = found_close {
                let raw: String = chars[i + 1..end_idx].iter().collect();
                let cleaned = collapse_whitespace(&raw);
                let char_len = cleaned.chars().count();
                let alnum_count = cleaned
                    .chars()
                    .filter(|c| c.is_alphanumeric() || is_cjk_char(*c))
                    .count();
                if (2..=24).contains(&char_len)
                    && alnum_count >= 2
                    && seen.insert(cleaned.to_lowercase())
                {
                    phrases.push(cleaned);
                }
                i = end_idx + 1;
                continue;
            }
        }
        i += 1;
    }

    phrases
}

fn is_cjk_hard_function_char(ch: char) -> bool {
    CJK_HARD_FUNCTION_CHARS.contains(&ch)
}

fn is_cjk_soft_aux_char(ch: char) -> bool {
    CJK_SOFT_AUX_CHARS.contains(&ch)
}

fn split_cjk_content_chunks(cjk_run: &[char]) -> Vec<Vec<char>> {
    let mut chunks = Vec::<Vec<char>>::new();
    let mut hard_buf = Vec::<char>::new();

    let flush_hard = |buf: &mut Vec<char>, out: &mut Vec<Vec<char>>| {
        if buf.len() == 2 {
            if !(is_cjk_soft_aux_char(buf[0]) && is_cjk_soft_aux_char(buf[1])) {
                out.push(buf.clone());
            }
        } else if buf.len() >= 3 {
            let mut soft_buf = Vec::<char>::new();
            for &ch in buf.iter() {
                if is_cjk_soft_aux_char(ch) {
                    if soft_buf.len() >= 2 {
                        out.push(std::mem::take(&mut soft_buf));
                    } else {
                        soft_buf.clear();
                    }
                } else {
                    soft_buf.push(ch);
                }
            }
            if soft_buf.len() >= 2 {
                out.push(soft_buf);
            }
        }
        buf.clear();
    };

    for &ch in cjk_run {
        if is_cjk_hard_function_char(ch) {
            flush_hard(&mut hard_buf, &mut chunks);
        } else {
            hard_buf.push(ch);
        }
    }
    flush_hard(&mut hard_buf, &mut chunks);

    chunks
}

/// Splits a `>= 4`-char CJK chunk into two trigram tiers:
/// - `primary`: stride-3 full-coverage trigrams (including the tail trigram) so every position
///   in a long chunk is represented without burning slots on redundant adjacent overlaps.
/// - `secondary`: the remaining offset-1 / offset-2 trigrams used only when budget remains.
fn split_strided_trigrams(chunk: &[char]) -> (Vec<String>, Vec<String>) {
    if chunk.len() < 3 {
        return (Vec::new(), Vec::new());
    }
    let last_start = chunk.len() - 3;
    let mut primary_starts = Vec::<usize>::new();
    let mut pos = 0usize;
    while pos < last_start {
        primary_starts.push(pos);
        pos += 3;
    }
    if primary_starts.last().copied() != Some(last_start) {
        primary_starts.push(last_start);
    }

    let primary_set: HashSet<usize> = primary_starts.iter().copied().collect();
    let mut primary = Vec::<String>::with_capacity(primary_starts.len());
    for start in primary_starts {
        let gram: String = chunk[start..start + 3].iter().collect();
        if !CJK_STOP_NGRAMS.contains(&gram.as_str()) {
            primary.push(gram);
        }
    }

    let mut secondary = Vec::<String>::new();
    for start in 0..=last_start {
        if primary_set.contains(&start) {
            continue;
        }
        let gram: String = chunk[start..start + 3].iter().collect();
        if !CJK_STOP_NGRAMS.contains(&gram.as_str()) {
            secondary.push(gram);
        }
    }

    (primary, secondary)
}

fn build_prioritized_fts_terms(
    user_input: &str,
    quoted_phrases: &[String],
    active_anchors: &[String],
) -> Vec<String> {
    build_prioritized_fts_terms_with_budget(
        user_input,
        quoted_phrases,
        active_anchors,
        MAX_FTS_QUERY_TERMS,
    )
}

fn build_prioritized_fts_terms_with_budget(
    user_input: &str,
    quoted_phrases: &[String],
    active_anchors: &[String],
    target_budget: usize,
) -> Vec<String> {
    let mut fts_terms = Vec::<String>::with_capacity(MAX_FTS_QUERY_TERMS);
    let mut seen_lower = HashSet::<String>::new();

    // Priority 1: Quoted / bracketed exact phrases (len 2..=24).
    for phrase in quoted_phrases {
        if fts_terms.len() >= MAX_FTS_QUERY_TERMS {
            return fts_terms;
        }
        if seen_lower.insert(phrase.to_lowercase()) {
            fts_terms.push(phrase.clone());
        }
    }

    // Priority 2: Active anchors (len >= 2).
    for anchor in active_anchors {
        if fts_terms.len() >= MAX_FTS_QUERY_TERMS {
            return fts_terms;
        }
        let trimmed = anchor.trim();
        if trimmed.chars().count() >= 2 && seen_lower.insert(trimmed.to_lowercase()) {
            fts_terms.push(trimmed.to_string());
        }
    }

    // Priority 3 & 4: Chinese function-word clause segmentation + ASCII alphanumeric words.
    let mut cjk_chunks = Vec::<Vec<char>>::new();
    let mut ascii_words = Vec::<String>::new();
    let mut ascii_buf = String::new();
    let mut cjk_buf = Vec::<char>::new();

    let flush_ascii = |buf: &mut String, out: &mut Vec<String>| {
        if buf.len() >= 2 {
            let lower = buf.to_ascii_lowercase();
            if !ASCII_STOP_WORDS.contains(&lower.as_str())
                && !lower.chars().all(|c| c.is_ascii_digit())
            {
                out.push(lower);
            }
        }
        buf.clear();
    };
    let flush_cjk = |buf: &mut Vec<char>, out: &mut Vec<Vec<char>>| {
        if buf.len() >= 2 {
            out.extend(split_cjk_content_chunks(buf));
        }
        buf.clear();
    };

    for ch in user_input.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            flush_cjk(&mut cjk_buf, &mut cjk_chunks);
            ascii_buf.push(ch);
        } else if is_cjk_char(ch) {
            flush_ascii(&mut ascii_buf, &mut ascii_words);
            cjk_buf.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut ascii_words);
            flush_cjk(&mut cjk_buf, &mut cjk_chunks);
        }
    }
    flush_ascii(&mut ascii_buf, &mut ascii_words);
    flush_cjk(&mut cjk_buf, &mut cjk_chunks);

    let mut long_candidates = Vec::<String>::new();
    let mut long_seen = seen_lower.clone();
    let mut push_long = |term: String| {
        let lower = term.to_lowercase();
        if !CJK_STOP_NGRAMS.contains(&lower.as_str()) && long_seen.insert(lower) {
            long_candidates.push(term);
        }
    };

    // 3a: Intact 3..=6 char CJK content chunks & ASCII words (fast FTS5 trigram / exact match).
    for chunk in &cjk_chunks {
        if (3..=6).contains(&chunk.len()) {
            let word: String = chunk.iter().collect();
            push_long(word);
        }
    }
    for word in ascii_words {
        push_long(word);
    }

    // 3b: Non-stopword 3-grams from >=4 char CJK chunks. First emit stride-3 full-coverage
    // trigrams (tighter chunks first so `婆山镇画` -> `婆山镇` always wins, while long clauses
    // cover their entire span evenly); then fill leftover slots round-robin from offset trigrams.
    let mut indexed_long_chunks: Vec<(usize, usize, &[char])> = cjk_chunks
        .iter()
        .enumerate()
        .filter(|(_, chunk)| chunk.len() >= 4)
        .map(|(idx, chunk)| (chunk.len(), idx, chunk.as_slice()))
        .collect();
    indexed_long_chunks.sort_by_key(|&(len, idx, _)| (len, idx));

    let mut secondary_buckets = Vec::<Vec<String>>::with_capacity(indexed_long_chunks.len());
    for (_, _, chunk) in &indexed_long_chunks {
        let (primary, secondary) = split_strided_trigrams(chunk);
        for gram in primary {
            push_long(gram);
        }
        if !secondary.is_empty() {
            secondary_buckets.push(secondary);
        }
    }
    let max_secondary_len = secondary_buckets.iter().map(Vec::len).max().unwrap_or(0);
    for round in 0..max_secondary_len {
        for bucket in &secondary_buckets {
            if let Some(gram) = bucket.get(round) {
                push_long(gram.clone());
            }
        }
    }

    // 4: Distinct 2-char CJK content words (capped at 6): intact 2-char chunks first, then
    // edge 2-grams (first 2, last 2) and inner pair boundaries for >=6 char chunks.
    let mut short_candidates = Vec::<String>::new();
    let mut short_seen = seen_lower.clone();
    let mut push_short = |term: String| {
        if short_candidates.len() >= MAX_FTS_SHORT_CJK_TERMS {
            return;
        }
        let lower = term.to_lowercase();
        if !CJK_STOP_NGRAMS.contains(&lower.as_str()) && short_seen.insert(lower) {
            short_candidates.push(term);
        }
    };

    for chunk in &cjk_chunks {
        if chunk.len() == 2 {
            let word: String = chunk.iter().collect();
            push_short(word);
        }
    }
    for chunk in &cjk_chunks {
        if chunk.len() >= 4 {
            let first: String = chunk[..2].iter().collect();
            let last: String = chunk[chunk.len() - 2..].iter().collect();
            push_short(first);
            push_short(last);
        }
    }
    for chunk in &cjk_chunks {
        if chunk.len() >= 6 {
            let mid_start: String = chunk[2..4].iter().collect();
            push_short(mid_start);
            if chunk.len() >= 8 {
                let near_end: String = chunk[chunk.len() - 4..chunk.len() - 2].iter().collect();
                push_short(near_end);
            }
        }
    }

    // Reserve slots for distinct 2-char CJK words within `target_budget` while prioritizing
    // Priority 3 terms; overflow candidates still populate up to `MAX_FTS_QUERY_TERMS`.
    let effective_budget = target_budget.min(MAX_FTS_QUERY_TERMS);
    let remaining = effective_budget.saturating_sub(fts_terms.len());
    let short_cap = if effective_budget >= MAX_FTS_QUERY_TERMS {
        MAX_FTS_SHORT_CJK_TERMS
    } else {
        (effective_budget / 3).clamp(2, MAX_FTS_SHORT_CJK_TERMS)
    };
    let short_reserve = short_candidates.len().min(short_cap).min(remaining);
    let long_budget = remaining.saturating_sub(short_reserve);

    let mut long_iter = long_candidates.into_iter();
    let mut long_taken = 0usize;
    while long_taken < long_budget && fts_terms.len() < MAX_FTS_QUERY_TERMS {
        let Some(term) = long_iter.next() else {
            break;
        };
        if seen_lower.insert(term.to_lowercase()) {
            fts_terms.push(term);
            long_taken += 1;
        }
    }

    let mut short_iter = short_candidates.into_iter();
    let mut short_taken = 0usize;
    while short_taken < short_reserve && fts_terms.len() < MAX_FTS_QUERY_TERMS {
        let Some(term) = short_iter.next() else {
            break;
        };
        if seen_lower.insert(term.to_lowercase()) {
            fts_terms.push(term);
            short_taken += 1;
        }
    }

    for term in long_iter {
        if fts_terms.len() >= MAX_FTS_QUERY_TERMS {
            break;
        }
        if seen_lower.insert(term.to_lowercase()) {
            fts_terms.push(term);
        }
    }

    for term in short_iter {
        if fts_terms.len() >= MAX_FTS_QUERY_TERMS {
            break;
        }
        if seen_lower.insert(term.to_lowercase()) {
            fts_terms.push(term);
        }
    }

    fts_terms
}

fn dedup_non_mechanics_units(units: Vec<CompiledUnit>) -> Vec<CompiledUnit> {
    let mut exempt_units = Vec::<CompiledUnit>::new();
    let mut dedup_pool = Vec::<CompiledUnit>::with_capacity(units.len());
    for unit in units {
        if is_gameplay_mechanics_unit(&unit) || is_turn_contract_unit(&unit) {
            exempt_units.push(unit);
        } else {
            dedup_pool.push(unit);
        }
    }
    let mut surviving = deduplicate_skill_units(dedup_pool);
    surviving.extend(exempt_units);
    surviving
}

#[derive(Debug, Clone, Default)]
struct SpecificKeyMatch {
    keys: Vec<String>,
    current_user_keys: Vec<String>,
    cont_prev_user_keys: Vec<String>,
    weight: f32,
}

type EntryKey = (String, i64);
type SpecificKeyHitMap = HashMap<EntryKey, SpecificKeyMatch>;
type AmbiguousKeyHitMap = HashMap<EntryKey, Vec<String>>;

#[allow(clippy::too_many_arguments)]
fn match_foreground_entry_keys(
    units: &[CompiledUnit],
    fg_entries: &HashMap<EntryKey, CompiledEntryRecord>,
    source_by_key: &HashMap<EntryKey, WorldEntry>,
    corpus_df: &HashMap<String, usize>,
    total_fg_entries: usize,
    query_signals: &QuerySignals,
    is_sensual_turn: bool,
    ambiguous_quarantined_refs: &mut Vec<String>,
) -> (SpecificKeyHitMap, AmbiguousKeyHitMap) {
    let sensory_entry_keys: HashSet<(String, i64)> = units
        .iter()
        .filter(|u| is_sensory_skill_unit(u))
        .map(|u| (u.book_name.clone(), u.uid))
        .collect();

    let mut entry_specific_keys = SpecificKeyHitMap::new();
    let mut entry_ambiguous_keys = AmbiguousKeyHitMap::new();

    for (entry_key, entry) in source_by_key {
        let entry_rec = &fg_entries[entry_key];
        let is_sensory_skill_entry = entry_rec.role_kind == EntrySemanticRole::ProceduralSkill
            && sensory_entry_keys.contains(entry_key);
        let allow_recent = match query_signals.turn_mode {
            TurnContinuityMode::TopicPivot => false,
            TurnContinuityMode::Continuation => true,
            TurnContinuityMode::Normal => is_sensual_turn || !is_sensory_skill_entry,
        };
        let mut spec_hits = Vec::<String>::new();
        let mut current_user_keys = Vec::<String>::new();
        let mut cont_prev_user_keys = Vec::<String>::new();
        let mut amb_hits = Vec::<String>::new();
        let mut seen_sub_keys = HashSet::<&str>::new();
        let mut best_key_weight = 0.0_f32;

        for raw_key in &entry.keys {
            for key in split_compound_world_key(raw_key) {
                if key.starts_with('/') || !seen_sub_keys.insert(key) {
                    continue;
                }
                let hit_user = literal_key_matches(
                    key,
                    &query_signals.active_user_text,
                    &query_signals.user_lower,
                );
                let hit_last_user_cont = !hit_user
                    && query_signals.turn_mode == TurnContinuityMode::Continuation
                    && !query_signals.last_user_lower.is_empty()
                    && literal_key_matches(key, "", &query_signals.last_user_lower);
                let hit_recent = !hit_user
                    && allow_recent
                    && (hit_last_user_cont
                        || literal_key_matches(
                            key,
                            &query_signals.recent_scan_text,
                            &query_signals.recent_scan_lower,
                        ));
                if !hit_user && !hit_recent {
                    continue;
                }

                let df = corpus_df.get(&key.to_lowercase()).copied().unwrap_or(1);
                let mut quality = classify_key(key, df, total_fg_entries);
                if is_sensory_skill_entry
                    && !is_sensual_turn
                    && MUNDANE_SENSORY_FALSE_POSITIVE_KEYS
                        .iter()
                        .any(|k| k.eq_ignore_ascii_case(key))
                {
                    quality = KeyQuality::AmbiguousGeneric;
                }

                match quality {
                    KeyQuality::Specific => {
                        spec_hits.push(key.to_string());
                        if hit_user {
                            current_user_keys.push(key.to_string());
                        } else if hit_last_user_cont {
                            cont_prev_user_keys.push(key.to_string());
                        }
                        let key_weight = if hit_user {
                            1.0
                        } else if query_signals.turn_mode == TurnContinuityMode::Continuation {
                            0.85
                        } else {
                            0.55
                        };
                        best_key_weight = best_key_weight.max(key_weight);
                    }
                    KeyQuality::AmbiguousShort | KeyQuality::AmbiguousGeneric => {
                        amb_hits.push(key.to_string());
                        ambiguous_quarantined_refs.push(format!(
                            "{}#{}[key={key}]",
                            entry.book_name, entry.uid
                        ));
                    }
                }
            }
        }

        if !spec_hits.is_empty() {
            entry_specific_keys.insert(
                entry_key.clone(),
                SpecificKeyMatch {
                    keys: spec_hits,
                    current_user_keys,
                    cont_prev_user_keys,
                    weight: best_key_weight,
                },
            );
        }
        if !amb_hits.is_empty() {
            entry_ambiguous_keys.insert(entry_key.clone(), amb_hits);
        }
    }

    (entry_specific_keys, entry_ambiguous_keys)
}

#[derive(Debug, Default)]
struct ActiveCorpusTermIdf {
    total_active_entries: usize,
    entry_df: HashMap<String, usize>,
}

impl ActiveCorpusTermIdf {
    fn weight(&self, term_lower: &str) -> f32 {
        if self.total_active_entries < 6 {
            return 1.0;
        }
        let Some(&df) = self.entry_df.get(term_lower) else {
            return 1.0;
        };
        if df == 0 {
            return 1.0;
        }
        let n = self.total_active_entries as f32;
        let df_f = df.min(self.total_active_entries) as f32;
        let ratio = df_f / n;
        if ratio >= 0.40 || (df >= 10 && ratio >= 0.25) {
            return 0.12;
        }
        let raw_idf = ((n + 1.0) / (df_f + 0.5)).ln();
        let max_idf = ((n + 1.0) / 1.5).ln().max(1.0);
        let normalized = (raw_idf / max_idf).clamp(0.0, 1.0);
        (0.18 + 1.10 * normalized * normalized).clamp(0.15, 1.28)
    }
}

fn build_active_corpus_term_idf(
    active_units: &[CompiledUnit],
    fg_entries: &HashMap<(String, i64), CompiledEntryRecord>,
    signals: &QuerySignals,
) -> ActiveCorpusTermIdf {
    let mut entry_texts = HashMap::<(&str, i64), String>::new();
    let mut matched_terms = HashSet::<String>::new();

    for t in &signals.user_terms {
        if t.chars().count() >= 2 {
            matched_terms.insert(t.clone());
        }
    }
    for t in &signals.anchor_terms {
        if t.chars().count() >= 2 {
            matched_terms.insert(t.clone());
        }
    }
    for t in &signals.fts_terms {
        let lower = t.to_lowercase();
        if lower.chars().count() >= 2 {
            matched_terms.insert(lower);
        }
    }

    for unit in active_units {
        let key = (unit.book_name.as_str(), unit.uid);
        let buf = entry_texts.entry(key).or_default();
        buf.push_str(&unit.title);
        buf.push('\n');
        buf.push_str(&unit.compact_text);
        buf.push('\n');
        for intent in &unit.trigger_intents {
            let trimmed = intent.trim();
            if trimmed.chars().count() >= 2 {
                let lower = trimmed.to_lowercase();
                if signals.user_lower.contains(&lower) || signals.history_lower.contains(&lower) {
                    matched_terms.insert(lower);
                }
                buf.push_str(trimmed);
                buf.push(' ');
            }
        }
        buf.push('\n');
    }

    let total_active_entries = entry_texts.len();
    if total_active_entries < 6 || matched_terms.is_empty() {
        return ActiveCorpusTermIdf {
            total_active_entries,
            entry_df: HashMap::new(),
        };
    }

    for (&(book_name, uid), buf) in &mut entry_texts {
        if let Some(rec) = fg_entries.get(&(book_name.to_string(), uid)) {
            for hint in &rec.disambiguation_hints {
                let trimmed = hint.trim();
                if trimmed.chars().count() >= 2 {
                    let lower = trimmed.to_lowercase();
                    if signals.user_lower.contains(&lower)
                        || signals.history_lower.contains(&lower)
                        || signals.anchor_terms.contains(&lower)
                    {
                        matched_terms.insert(lower);
                    }
                    buf.push_str(trimmed);
                    buf.push(' ');
                }
            }
        }
    }

    let lowered_entries: Vec<String> = entry_texts.into_values().map(|s| s.to_lowercase()).collect();
    let mut entry_df = HashMap::<String, usize>::with_capacity(matched_terms.len());
    for term in matched_terms {
        let df = lowered_entries
            .iter()
            .filter(|haystack| haystack.contains(term.as_str()))
            .count();
        if df > 0 {
            entry_df.insert(term, df);
        }
    }

    ActiveCorpusTermIdf {
        total_active_entries,
        entry_df,
    }
}

#[allow(clippy::too_many_arguments)]
fn evaluate_unit_candidate(
    unit: &CompiledUnit,
    entry_rec: &CompiledEntryRecord,
    source_constant: bool,
    entry_specific_keys: &SpecificKeyHitMap,
    entry_ambiguous_keys: &AmbiguousKeyHitMap,
    fts_scores: &HashMap<String, f32>,
    query_signals: &QuerySignals,
    term_idf: &ActiveCorpusTermIdf,
    is_sensual_turn: bool,
) -> CandidateEval {
    let entry_key = (unit.book_name.clone(), unit.uid);
    let mut eval = CandidateEval {
        unit: unit.clone(),
        entry: entry_rec.clone(),
        source_constant,
        reasons: Vec::new(),
        matched_specific_keys: Vec::new(),
        matched_current_user_keys: Vec::new(),
        matched_cont_prev_user_keys: Vec::new(),
        matched_ambiguous_keys: Vec::new(),
        score: 0.0,
        lexical_evidence: 0.0,
        ppr_score: 0.0,
        corroborating_hint_hits: 0,
        multi_facet_converged: false,
    };

    // Key matching signals.
    if let Some(hit) = entry_specific_keys.get(&entry_key) {
        eval.push_reason(CandidateReason::ExactKey);
        eval.matched_specific_keys = hit.keys.clone();
        eval.matched_current_user_keys = hit.current_user_keys.clone();
        eval.matched_cont_prev_user_keys = hit.cont_prev_user_keys.clone();
        let facet_mult = if unit.facet == "core" { 1.0 } else { 0.82 };
        eval.score += hit.weight * 2.2 * facet_mult;
    }
    if let Some(amb_keys) = entry_ambiguous_keys.get(&entry_key) {
        eval.matched_ambiguous_keys = amb_keys.clone();
        if !eval.has_reason(CandidateReason::ExactKey) {
            eval.push_reason(CandidateReason::AmbiguousKey);
            eval.score += 0.15;
        }
    }

    // FTS lexical hit.
    if let Some(&fts_score) = fts_scores.get(&unit.unit_id) {
        eval.push_reason(CandidateReason::LexicalFts);
        eval.lexical_evidence += fts_score;
        eval.score += fts_score;
    }

    // In-memory CJK/ASCII semantic/intent/disambiguation overlap.
    let (overlap_score, hint_hits) =
        score_unit_semantic_overlap(unit, entry_rec, query_signals, term_idf, is_sensual_turn);
    eval.corroborating_hint_hits = hint_hits;
    if overlap_score > 0.0 {
        eval.push_reason(CandidateReason::IntentOverlap);
        eval.lexical_evidence += overlap_score;
        eval.score += overlap_score;
    }

    if eval.is_core_book_skill() {
        eval.push_reason(CandidateReason::BookSkill);
        if source_constant {
            eval.score += 0.45;
        } else {
            eval.score += 0.20;
        }
    } else if source_constant && eval.unit.unit_kind != UnitKind::SkillDirective {
        eval.push_reason(CandidateReason::ConstantPrior);
        eval.score += 0.35;
    }

    eval
}

#[allow(clippy::too_many_arguments)]
fn select_coarse_prefilter_units(
    raw_fg_units: &[CompiledUnit],
    raw_units_by_entry: &HashMap<(String, i64), Vec<usize>>,
    fg_entries: &HashMap<(String, i64), CompiledEntryRecord>,
    source_by_key: &HashMap<(String, i64), WorldEntry>,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    compiled_triples: &[CompiledTriple],
    entry_specific_keys: &SpecificKeyHitMap,
    entry_ambiguous_keys: &AmbiguousKeyHitMap,
    fts_scores: &HashMap<String, f32>,
    fts_ordered_ids: &[String],
    active_anchors: &[String],
    query_signals: &QuerySignals,
    is_sensual_turn: bool,
) -> (Vec<CompiledUnit>, Vec<usize>) {
    let raw_units_by_id: HashMap<&str, usize> = raw_fg_units
        .iter()
        .enumerate()
        .map(|(idx, u)| (u.unit_id.as_str(), idx))
        .collect();

    struct CoarsePoolBuilder<'a> {
        raw_fg_units: &'a [CompiledUnit],
        is_sensual_turn: bool,
        sensory_cap: usize,
        sensory_count: usize,
        direct_sensory_bypass_count: usize,
        seen_coarse: HashSet<usize>,
        selected_indices: Vec<usize>,
        strong_coarse_indices: HashSet<usize>,
        strong_entry_keys: HashSet<(String, i64)>,
    }

    impl<'a> CoarsePoolBuilder<'a> {
        fn try_add(&mut self, idx: usize, is_strong: bool) -> bool {
            self.try_add_with_sensory_bypass(idx, is_strong, false)
        }

        fn try_add_with_sensory_bypass(
            &mut self,
            idx: usize,
            is_strong: bool,
            allow_direct_sensory_bypass: bool,
        ) -> bool {
            let unit = &self.raw_fg_units[idx];
            if !self.seen_coarse.insert(idx) {
                if is_strong && (!is_sensory_skill_unit(unit) || self.is_sensual_turn) {
                    self.strong_coarse_indices.insert(idx);
                    self.strong_entry_keys
                        .insert((unit.book_name.clone(), unit.uid));
                }
                return false;
            }
            if is_sensory_skill_unit(unit) {
                if !self.is_sensual_turn && allow_direct_sensory_bypass {
                    if self.direct_sensory_bypass_count >= COARSE_MAX_DIRECT_SENSORY_UNITS_ORDINARY {
                        self.seen_coarse.remove(&idx);
                        return false;
                    }
                    self.direct_sensory_bypass_count += 1;
                } else if self.sensory_count >= self.sensory_cap {
                    self.seen_coarse.remove(&idx);
                    return false;
                }
                self.sensory_count += 1;
            }
            self.selected_indices.push(idx);
            if is_strong && (!is_sensory_skill_unit(unit) || self.is_sensual_turn) {
                self.strong_coarse_indices.insert(idx);
                self.strong_entry_keys
                    .insert((unit.book_name.clone(), unit.uid));
            }
            true
        }
    }

    let mut pool = CoarsePoolBuilder {
        raw_fg_units,
        is_sensual_turn,
        sensory_cap: if is_sensual_turn {
            COARSE_MAX_SENSORY_UNITS_SENSUAL
        } else {
            COARSE_MAX_SENSORY_UNITS_ORDINARY
        },
        sensory_count: 0,
        direct_sensory_bypass_count: 0,
        seen_coarse: HashSet::new(),
        selected_indices: Vec::with_capacity(256),
        strong_coarse_indices: HashSet::new(),
        strong_entry_keys: HashSet::new(),
    };

    let giant_match_terms: Vec<String> = {
        let mut terms = Vec::<String>::new();
        let mut seen = HashSet::<String>::new();
        for t in &query_signals.fts_terms {
            let lower = t.to_lowercase();
            if lower.chars().count() >= 2 && seen.insert(lower.clone()) {
                terms.push(lower);
            }
        }
        for t in &query_signals.user_terms {
            if t.chars().count() >= 2 && seen.insert(t.clone()) {
                terms.push(t.clone());
            }
        }
        terms
    };

    // (0) Always include pinned non-Global `turn_contract` units (capped at 24, `is_strong = false`
    //     so they never distort PPR seeds) so mandatory per-turn contracts survive even on
    //     7,200-entry multi-book corpora.
    let mut pinned_contract_indices: Vec<usize> = raw_fg_units
        .iter()
        .enumerate()
        .filter_map(|(idx, unit)| {
            let entry_key = (unit.book_name.clone(), unit.uid);
            let source_constant = source_by_key.get(&entry_key).is_some_and(|e| e.constant);
            is_pinned_turn_contract(unit, source_constant, book_scope_by_name).then_some(idx)
        })
        .collect();
    pinned_contract_indices.sort_by(|&a, &b| {
        let ua = &raw_fg_units[a];
        let ub = &raw_fg_units[b];
        let pa = book_scope_by_name
            .get(&ua.book_name)
            .map_or(u8::MAX, |s| scope_priority(*s));
        let pb = book_scope_by_name
            .get(&ub.book_name)
            .map_or(u8::MAX, |s| scope_priority(*s));
        pa.cmp(&pb)
            .then_with(|| ua.book_name.cmp(&ub.book_name))
            .then_with(|| ua.uid.cmp(&ub.uid))
            .then_with(|| ua.byte_start.cmp(&ub.byte_start))
            .then_with(|| ua.unit_id.cmp(&ub.unit_id))
    });
    for idx in pinned_contract_indices
        .into_iter()
        .take(COARSE_MAX_PINNED_TURN_CONTRACT_UNITS)
    {
        pool.try_add(idx, false);
    }

    // (a) Entries with ExactKey hits MUST run BEFORE Step (c) fuzzy FTS hits so explicit
    //     ExactKey sensory entries (e.g. `VR洗脑电击联动头盔`, `射鞋`, `真丝袜`/`鹿皮莫卡辛`)
    //     are never starved behind a flood of fuzzy FTS sensory matches. Prioritize direct
    //     user/continuation keys, longer specific keys, and FTS-corroborated entries first,
    //     and cap giant/multi-unit sensory entries at 4 prioritized units per entry.
    struct ExactEntryCandidate<'a> {
        entry_key: &'a EntryKey,
        weight: f32,
        has_direct_key: bool,
        max_key_chars: usize,
        best_fts: f32,
    }

    let mut exact_entries: Vec<ExactEntryCandidate<'_>> = entry_specific_keys
        .iter()
        .map(|(entry_key, hit)| {
            let cont_active = query_signals.turn_mode == TurnContinuityMode::Continuation;
            let has_direct_key =
                !hit.current_user_keys.is_empty() || (cont_active && !hit.cont_prev_user_keys.is_empty());
            let max_key_chars = if has_direct_key {
                hit.current_user_keys
                    .iter()
                    .chain(if cont_active {
                        hit.cont_prev_user_keys.as_slice()
                    } else {
                        &[]
                    })
                    .map(|s| s.chars().count())
                    .max()
                    .unwrap_or(0)
            } else {
                hit.keys
                    .iter()
                    .map(|s| s.chars().count())
                    .max()
                    .unwrap_or(0)
            };
            let best_fts = raw_units_by_entry
                .get(entry_key)
                .map(|idxs| {
                    idxs.iter()
                        .filter_map(|&idx| fts_scores.get(&raw_fg_units[idx].unit_id).copied())
                        .fold(0.0_f32, f32::max)
                })
                .unwrap_or(0.0);
            ExactEntryCandidate {
                entry_key,
                weight: hit.weight,
                has_direct_key,
                max_key_chars,
                best_fts,
            }
        })
        .collect();
    exact_entries.sort_by(|a, b| {
        b.weight
            .total_cmp(&a.weight)
            .then_with(|| b.has_direct_key.cmp(&a.has_direct_key))
            .then_with(|| b.max_key_chars.cmp(&a.max_key_chars))
            .then_with(|| b.best_fts.total_cmp(&a.best_fts))
            .then_with(|| a.entry_key.cmp(b.entry_key))
    });

    for candidate in exact_entries {
        let entry_key = candidate.entry_key;
        let Some(indices) = raw_units_by_entry.get(entry_key) else {
            continue;
        };
        let is_direct_specific_sensory = !is_sensual_turn
            && !source_by_key.get(entry_key).is_some_and(|e| e.constant)
            && entry_specific_keys.get(entry_key).is_some_and(|hit| {
                hit.current_user_keys
                    .iter()
                    .any(|k| k.chars().count() >= 3)
                    || (query_signals.turn_mode == TurnContinuityMode::Continuation
                        && hit
                            .cont_prev_user_keys
                            .iter()
                            .any(|k| k.chars().count() >= 3))
            });
        let sensory_unit_count = indices
            .iter()
            .filter(|&&idx| is_sensory_skill_unit(&raw_fg_units[idx]))
            .count();
        let entry_sensory_cap = (sensory_unit_count > COARSE_MAX_EXACT_SENSORY_UNITS_PER_ENTRY)
            .then_some(COARSE_MAX_EXACT_SENSORY_UNITS_PER_ENTRY);
        let mut entry_sensory_added = 0usize;
        let mut try_add_exact = |pool: &mut CoarsePoolBuilder<'_>, idx: usize| -> bool {
            let is_sensory = is_sensory_skill_unit(&raw_fg_units[idx]);
            if is_sensory && entry_sensory_cap.is_some_and(|cap| entry_sensory_added >= cap) {
                return false;
            }
            let added = pool.try_add_with_sensory_bypass(idx, true, is_direct_specific_sensory);
            if added && is_sensory {
                entry_sensory_added += 1;
            }
            added
        };

        if indices.len() <= GIANT_ENTRY_UNIT_THRESHOLD && entry_sensory_cap.is_none() {
            for &idx in indices {
                try_add_exact(&mut pool, idx);
            }
            continue;
        }

        // Giant entry (> 24 units, e.g., 60-unit character sheet) or multi-unit sensory entry:
        // 1. Keep `core` / `u00` unit(s).
        let mut added_core = false;
        for &idx in indices {
            if raw_fg_units[idx].facet == "core" {
                try_add_exact(&mut pool, idx);
                added_core = true;
            }
        }
        if !added_core && let Some(&first_idx) = indices.first() {
            try_add_exact(&mut pool, first_idx);
        }

        // 2. Keep all units of this entry matched by FTS (`fts_scores` is precomputed before
        //    coarse prefilter selection).
        for &idx in indices {
            if fts_scores.contains_key(&raw_fg_units[idx].unit_id) {
                try_add_exact(&mut pool, idx);
            }
        }

        // 3. Score remaining units against non-entry-key query terms so deep outfit/voice/ability
        //    facets (e.g. `#u53:voice` matching `睡意满满忙碌DAY`) always beat generic sibling cards.
        let excluded_keys: HashSet<String> = entry_specific_keys
            .get(entry_key)
            .map(|hit| hit.keys.iter().map(|k| k.to_lowercase()).collect())
            .unwrap_or_default();
        let entry_terms: Vec<&str> = giant_match_terms
            .iter()
            .filter(|t| !excluded_keys.contains(t.as_str()))
            .map(String::as_str)
            .collect();

        if !entry_terms.is_empty() {
            let mut scored_siblings = Vec::<(usize, usize)>::new();
            for &idx in indices {
                if pool.seen_coarse.contains(&idx) {
                    continue;
                }
                let unit = &raw_fg_units[idx];
                let haystack = format!(
                    "{}\n{}\n{}\n{}",
                    unit.title,
                    unit.compact_text,
                    unit.activation_condition,
                    unit.trigger_intents.join(" ")
                )
                .to_lowercase();
                let mut hit_weight = 0usize;
                for &term in &entry_terms {
                    if haystack.contains(term) {
                        hit_weight += term.chars().count().min(8);
                    }
                }
                if hit_weight > 0 {
                    scored_siblings.push((hit_weight, idx));
                }
            }
            scored_siblings.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
            for (_, idx) in scored_siblings.into_iter().take(GIANT_ENTRY_MATCHED_UNITS_CAP) {
                try_add_exact(&mut pool, idx);
            }
        }

        // 4. Keep up to the first 16 units in `byte_start` order for baseline card coverage.
        for &idx in indices.iter().take(GIANT_ENTRY_INITIAL_UNITS) {
            try_add_exact(&mut pool, idx);
        }
    }

    // (c) All units returned by `search_units_fts` (up to 60).
    let mut fts_entry_stats = HashMap::<(String, i64), (usize, usize)>::new();
    let mut fts_entry_order = Vec::<(String, i64)>::new();
    for (rank_idx, unit_id) in fts_ordered_ids.iter().enumerate() {
        if let Some(&idx) = raw_units_by_id.get(unit_id.as_str()) {
            let unit = &raw_fg_units[idx];
            let entry_key = (unit.book_name.clone(), unit.uid);
            let is_quarantined_only = entry_ambiguous_keys.contains_key(&entry_key)
                && !entry_specific_keys.contains_key(&entry_key);
            pool.try_add(idx, !is_quarantined_only);

            let entry_is_pure_sensory = raw_units_by_entry.get(&entry_key).is_some_and(|idxs| {
                !idxs.is_empty() && idxs.iter().all(|&i| is_sensory_skill_unit(&raw_fg_units[i]))
            });
            if !is_quarantined_only && (is_sensual_turn || !entry_is_pure_sensory) {
                fts_entry_stats
                    .entry(entry_key.clone())
                    .and_modify(|(hits, _)| *hits += 1)
                    .or_insert_with(|| {
                        fts_entry_order.push(entry_key);
                        (1, rank_idx)
                    });
            }
        }
    }

    // (c.5) FTS Entry Core & Sibling Hydration: for the top 20 unique qualifying FTS-hit
    //       entries, hydrate the entry's `core` card + up to 3 highest-overlap sibling facets
    //       so scattered zero-keyword clues converge with the entity's core profile.
    for entry_key in fts_entry_order
        .into_iter()
        .take(COARSE_FTS_HYDRATE_MAX_ENTRIES)
    {
        let Some(indices) = raw_units_by_entry.get(&entry_key) else {
            continue;
        };
        if indices.is_empty() {
            continue;
        }
        let (hit_count, best_rank_idx) = fts_entry_stats
            .get(&entry_key)
            .copied()
            .unwrap_or((1, usize::MAX));

        // 1. Hydrate `core` unit (falling back to `indices[0]`).
        let core_idx = indices
            .iter()
            .copied()
            .find(|&idx| raw_fg_units[idx].facet == "core")
            .unwrap_or(indices[0]);
        let core_is_strong = hit_count >= 2 || best_rank_idx < 10;
        pool.try_add(core_idx, core_is_strong);

        // 2. Scan up to 40 remaining sibling units against non-book, non-stopword query terms
        //    and hydrate up to 3 highest-overlap sibling units.
        let book_lower = entry_key.0.trim().to_lowercase();
        let entry_terms: Vec<&str> = giant_match_terms
            .iter()
            .filter(|t| {
                !CJK_STOP_NGRAMS.contains(&t.as_str())
                    && !ASCII_STOP_WORDS.contains(&t.as_str())
                    && (book_lower.is_empty()
                        || (t.as_str() != book_lower.as_str()
                            && !book_lower.contains(t.as_str())))
            })
            .map(String::as_str)
            .collect();

        if !entry_terms.is_empty() {
            let mut scored_siblings = Vec::<(usize, usize, usize)>::new();
            for idx in indices
                .iter()
                .copied()
                .filter(|idx| !pool.seen_coarse.contains(idx))
                .take(COARSE_FTS_HYDRATE_SCAN_UNITS_PER_ENTRY)
            {
                let unit = &raw_fg_units[idx];
                let haystack = format!(
                    "{}\n{}\n{}\n{}",
                    unit.title,
                    unit.compact_text,
                    unit.activation_condition,
                    unit.trigger_intents.join(" ")
                )
                .to_lowercase();
                let mut hit_weight = 0usize;
                let mut distinct_hits = 0usize;
                for &term in &entry_terms {
                    if haystack.contains(term) {
                        distinct_hits += 1;
                        hit_weight += term.chars().count().min(8);
                    }
                }
                if hit_weight > 0 {
                    scored_siblings.push((hit_weight, distinct_hits, idx));
                }
            }
            scored_siblings.sort_by(|a, b| {
                b.0.cmp(&a.0)
                    .then_with(|| b.1.cmp(&a.1))
                    .then_with(|| a.2.cmp(&b.2))
            });
            for (_, distinct_hits, idx) in scored_siblings
                .into_iter()
                .take(COARSE_FTS_HYDRATE_MAX_SIBLINGS_PER_ENTRY)
            {
                pool.try_add(idx, distinct_hits >= 1);
            }
        }
    }

    // (f) Units whose `(book_name, uid)` matches an `active_anchor` (title/comment/key substring).
    let anchor_lowers: Vec<String> = active_anchors
        .iter()
        .map(|a| a.trim().to_lowercase())
        .filter(|a| a.chars().count() >= 2)
        .collect();
    if !anchor_lowers.is_empty() {
        let mut anchor_matched_entries = HashSet::<(String, i64)>::new();
        for (entry_key, entry) in source_by_key {
            let comment_lower = entry.comment.to_lowercase();
            let hit = anchor_lowers.iter().any(|a| {
                comment_lower.contains(a.as_str())
                    || entry.keys.iter().any(|k| k.to_lowercase().contains(a.as_str()))
            });
            if hit {
                anchor_matched_entries.insert(entry_key.clone());
            }
        }
        for unit in raw_fg_units {
            let title_lower = unit.title.to_lowercase();
            if anchor_lowers.iter().any(|a| title_lower.contains(a.as_str())) {
                anchor_matched_entries.insert((unit.book_name.clone(), unit.uid));
            }
        }

        let mut sorted_anchor_entries: Vec<(String, i64)> =
            anchor_matched_entries.into_iter().collect();
        sorted_anchor_entries.sort();
        let mut anchor_added = 0usize;
        for entry_key in sorted_anchor_entries {
            if anchor_added >= COARSE_MAX_ANCHOR_UNITS {
                break;
            }
            let Some(indices) = raw_units_by_entry.get(&entry_key) else {
                continue;
            };
            let mut per_entry_added = 0usize;
            for &idx in indices {
                if anchor_added >= COARSE_MAX_ANCHOR_UNITS
                    || per_entry_added >= GIANT_ENTRY_INITIAL_UNITS
                {
                    break;
                }
                let title_hit = anchor_lowers
                    .iter()
                    .any(|a| raw_fg_units[idx].title.to_lowercase().contains(a.as_str()));
                if raw_fg_units[idx].facet == "core" || title_hit || per_entry_added < 4 {
                    if pool.try_add(idx, true) {
                        anchor_added += 1;
                    }
                    per_entry_added += 1;
                }
            }
        }
    }

    // (d) `gameplay_mechanics` units: 1 representative unit per mechanics entry, capped at 30.
    //     Sibling mechanics units for any selected entry are hydrated on-demand before closure.
    let mut mechanics_candidates = Vec::<((u8, bool, String, i64), usize)>::new();
    for (entry_key, indices) in raw_units_by_entry {
        let mech_indices: Vec<usize> = indices
            .iter()
            .copied()
            .filter(|&idx| is_gameplay_mechanics_unit(&raw_fg_units[idx]))
            .collect();
        if mech_indices.is_empty() {
            continue;
        }

        let mut best_idx = mech_indices[0];
        let mut best_unit_rank = (0u8, 0.0_f32);
        for &idx in &mech_indices {
            let unit = &raw_fg_units[idx];
            let fts = fts_scores.get(&unit.unit_id).copied().unwrap_or(0.0);
            let intent_hit = unit.trigger_intents.iter().any(|intent| {
                let l = intent.trim().to_lowercase();
                l.chars().count() >= 2
                    && (query_signals.user_lower.contains(&l)
                        || (query_signals.turn_mode != TurnContinuityMode::TopicPivot
                            && query_signals.history_lower.contains(&l)))
            });
            let rank = if fts > 0.0 {
                (2u8, fts)
            } else if intent_hit {
                (1u8, 1.0)
            } else {
                (0u8, 0.0)
            };
            if rank.0 > best_unit_rank.0
                || (rank.0 == best_unit_rank.0 && rank.1 > best_unit_rank.1)
            {
                best_unit_rank = rank;
                best_idx = idx;
            }
        }

        let tier = if entry_specific_keys.contains_key(entry_key) {
            3u8
        } else {
            best_unit_rank.0
        };
        let is_constant = source_by_key.get(entry_key).is_some_and(|e| e.constant);
        mechanics_candidates.push(((tier, is_constant, entry_key.0.clone(), entry_key.1), best_idx));
    }
    mechanics_candidates.sort_by(|a, b| {
        b.0.0
            .cmp(&a.0.0)
            .then_with(|| b.0.1.cmp(&a.0.1))
            .then_with(|| a.0.2.cmp(&b.0.2))
            .then_with(|| a.0.3.cmp(&b.0.3))
    });
    for (_, rep_idx) in mechanics_candidates
        .into_iter()
        .take(COARSE_MAX_MECHANICS_ENTRIES)
    {
        pool.try_add(rep_idx, false);
    }

    // (b) Quarantined `AmbiguousKey` entries: strictly 1 representative unit per entry
    //     (preferring `facet == "core"` or lowest `byte_start`), prioritizing corroborated hints.
    let mut quarantined_entries = Vec::<(bool, &(String, i64))>::new();
    for entry_key in entry_ambiguous_keys.keys() {
        if entry_specific_keys.contains_key(entry_key) {
            continue;
        }
        let book_lower = entry_key.0.trim().to_lowercase();
        let has_hint_hit = fg_entries.get(entry_key).is_some_and(|rec| {
            rec.disambiguation_hints.iter().any(|hint| {
                let trimmed = hint.trim();
                let lower = trimmed.to_lowercase();
                trimmed.chars().count() >= 2
                    && (book_lower.is_empty()
                        || (lower != book_lower && !book_lower.contains(&lower)))
                    && (query_signals.user_lower.contains(&lower)
                        || (query_signals.turn_mode != TurnContinuityMode::TopicPivot
                            && query_signals.history_lower.contains(&lower))
                        || query_signals.anchor_terms.contains(&lower))
            })
        });
        quarantined_entries.push((has_hint_hit, entry_key));
    }
    quarantined_entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));

    let mut non_sensory_quarantined_added = 0usize;
    for (_, entry_key) in quarantined_entries {
        let Some(indices) = raw_units_by_entry.get(entry_key) else {
            continue;
        };
        let rep_idx = indices
            .iter()
            .copied()
            .find(|&idx| raw_fg_units[idx].facet == "core")
            .unwrap_or(indices[0]);
        let is_sensory = is_sensory_skill_unit(&raw_fg_units[rep_idx]);
        if !is_sensory && non_sensory_quarantined_added >= COARSE_MAX_QUARANTINED_ENTRIES {
            continue;
        }
        if pool.try_add(rep_idx, false) && !is_sensory {
            non_sensory_quarantined_added += 1;
        }
    }

    // (e) `constant == true` entries: up to 2 non-`sensory_craft` units per entry (capped at 40
    //     total); on sensual turns also admit up to 12 `sensory_craft` constant units.
    let mut constant_entries: Vec<(&(String, i64), bool)> = source_by_key
        .iter()
        .filter(|(_, e)| e.constant)
        .map(|(k, _)| {
            let is_prose = raw_units_by_entry.get(k).is_some_and(|idxs| {
                idxs.iter().any(|&i| {
                    raw_fg_units[i].unit_kind == UnitKind::SkillDirective
                        && matches!(
                            raw_fg_units[i].domain_slot.as_str(),
                            "prose_backbone" | "prose_style"
                        )
                })
            });
            (k, is_prose)
        })
        .collect();
    constant_entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    let mut constant_non_sensory_added = 0usize;
    let mut constant_sensory_added = 0usize;
    for (entry_key, _) in constant_entries {
        let Some(indices) = raw_units_by_entry.get(entry_key) else {
            continue;
        };
        let mut entry_non_sensory = 0usize;
        let mut entry_sensory = 0usize;

        for &idx in indices {
            let unit = &raw_fg_units[idx];
            if is_sensory_skill_unit(unit) {
                if is_sensual_turn
                    && constant_sensory_added < COARSE_MAX_SENSUAL_CONSTANT_UNITS
                    && entry_sensory < 2
                    && pool.try_add(idx, false)
                {
                    constant_sensory_added += 1;
                    entry_sensory += 1;
                }
            } else if constant_non_sensory_added < COARSE_MAX_CONSTANT_UNITS
                && entry_non_sensory < 2
            {
                if pool.try_add(idx, false) {
                    constant_non_sensory_added += 1;
                }
                entry_non_sensory += 1;
            }
        }
    }

    // (g) 1-Hop Triple Expansion into Coarse Pool: collect specific entity/subject strings from
    //     active anchors, matched strong coarse entries, and their triples, then scan
    //     `compiled_triples` in a fast pass to pull up to 60 linked 1-hop units.
    let mut seed_entities = HashSet::<String>::new();
    let mut insert_seed_entity = |raw: &str| {
        let trimmed = raw.trim();
        if trimmed.chars().count() < 2 {
            return;
        }
        let norm = trimmed.to_lowercase();
        if CJK_STOP_NGRAMS.contains(&norm.as_str()) || ASCII_STOP_WORDS.contains(&norm.as_str()) {
            return;
        }
        if classify_key(trimmed, 1, 1) == KeyQuality::Specific {
            seed_entities.insert(norm);
        }
    };

    for anchor in active_anchors {
        insert_seed_entity(anchor);
    }
    for entry_key in &pool.strong_entry_keys {
        if let Some(source) = source_by_key.get(entry_key) {
            let subject_label = source
                .comment
                .split("ACU_SKILL_META_START")
                .next()
                .unwrap_or(&source.comment);
            insert_seed_entity(subject_label);
            for raw_key in &source.keys {
                for key in split_compound_world_key(raw_key) {
                    if !key.starts_with('/') {
                        insert_seed_entity(key);
                    }
                }
            }
        }
        if let Some(rec) = fg_entries.get(entry_key) {
            let book_lower = entry_key.0.trim().to_lowercase();
            for hint in &rec.disambiguation_hints {
                let lower = hint.trim().to_lowercase();
                if book_lower.is_empty() || (lower != book_lower && !book_lower.contains(&lower)) {
                    insert_seed_entity(hint);
                }
            }
        }
    }

    // Pass 1a: collect 1-hop neighbor entities referenced by triples on strong coarse units.
    for triple in compiled_triples {
        if let Some(&unit_idx) = raw_units_by_id.get(triple.unit_id.as_str())
            && pool.strong_coarse_indices.contains(&unit_idx)
        {
            insert_seed_entity(&triple.subject);
            insert_seed_entity(&triple.object);
        }
    }

    // Pass 1b: single-pass scan over `compiled_triples` matching `user_lower` or `seed_entities`.
    let mut seed_matched_triple_indices = Vec::<usize>::new();
    let mut triple_expansion_scores = HashMap::<usize, f32>::new();
    let match_entity = |raw: &str| -> f32 {
        let trimmed = raw.trim();
        if trimmed.chars().count() < 2 {
            return 0.0;
        }
        let norm = trimmed.to_lowercase();
        if CJK_STOP_NGRAMS.contains(&norm.as_str()) || ASCII_STOP_WORDS.contains(&norm.as_str()) {
            return 0.0;
        }
        if query_signals.user_lower.contains(&norm)
            && classify_key(trimmed, 1, 1) == KeyQuality::Specific
        {
            2.0
        } else if seed_entities.contains(&norm) {
            1.0
        } else {
            0.0
        }
    };

    for (triple_idx, triple) in compiled_triples.iter().enumerate() {
        let Some(&unit_idx) = raw_units_by_id.get(triple.unit_id.as_str()) else {
            continue;
        };
        let hit_weight = match_entity(&triple.subject).max(match_entity(&triple.object));
        if hit_weight <= 0.0 {
            continue;
        }
        seed_matched_triple_indices.push(triple_idx);
        if !pool.seen_coarse.contains(&unit_idx) {
            let w = if triple.weight.is_finite() && triple.weight > 0.0 {
                triple.weight
            } else {
                0.8
            };
            let priority = hit_weight * w;
            triple_expansion_scores
                .entry(unit_idx)
                .and_modify(|s| *s = s.max(priority))
                .or_insert(priority);
        }
    }

    let mut ranked_expansions: Vec<(usize, f32)> = triple_expansion_scores.into_iter().collect();
    ranked_expansions.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| raw_fg_units[a.0].unit_id.cmp(&raw_fg_units[b.0].unit_id))
    });
    let mut triple_added = 0usize;
    for (unit_idx, _) in ranked_expansions {
        if triple_added >= COARSE_MAX_TRIPLE_EXPANSION_UNITS {
            break;
        }
        if pool.try_add(unit_idx, false) {
            triple_added += 1;
        }
    }

    let coarse_units: Vec<CompiledUnit> = pool
        .selected_indices
        .into_iter()
        .map(|idx| raw_fg_units[idx].clone())
        .collect();
    (coarse_units, seed_matched_triple_indices)
}

#[allow(clippy::too_many_arguments)]
fn hydrate_selected_entry_siblings(
    plan: &ReconstructionPlan,
    raw_fg_units: &[CompiledUnit],
    raw_units_by_entry: &HashMap<(String, i64), Vec<usize>>,
    fg_entries: &HashMap<(String, i64), CompiledEntryRecord>,
    source_by_key: &HashMap<(String, i64), WorldEntry>,
    entry_specific_keys: &SpecificKeyHitMap,
    entry_ambiguous_keys: &AmbiguousKeyHitMap,
    fts_scores: &HashMap<String, f32>,
    query_signals: &QuerySignals,
    term_idf: &ActiveCorpusTermIdf,
    is_sensual_turn: bool,
    candidates_by_id: &mut HashMap<String, CandidateEval>,
    unit_ids_by_entry: &mut HashMap<(String, i64), Vec<String>>,
) {
    let mut referenced_entries = HashSet::<(String, i64)>::new();
    let mut character_referenced_entries = HashSet::<(String, i64)>::new();
    for uid in &plan.selected_characters {
        if let Some(cand) = candidates_by_id.get(uid) {
            let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
            referenced_entries.insert(entry_key.clone());
            character_referenced_entries.insert(entry_key);
        }
    }
    for uid in plan
        .selected_world_facts
        .iter()
        .chain(plan.selected_skills.iter())
        .chain(plan.selected_references.iter())
        .chain(plan.need_verbatim_spans.iter())
    {
        if let Some(cand) = candidates_by_id.get(uid) {
            let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
            referenced_entries.insert(entry_key.clone());
            if cand.unit.unit_kind == UnitKind::EntityFacet
                && cand.unit.facet != "core"
                && is_character_unit(cand)
            {
                character_referenced_entries.insert(entry_key);
            }
        }
    }

    let detail_question = is_verbatim_detail_question(&query_signals.user_lower);
    for entry_key in referenced_entries {
        let Some(indices) = raw_units_by_entry.get(&entry_key) else {
            continue;
        };
        let Some(entry_rec) = fg_entries.get(&entry_key) else {
            continue;
        };
        let source_constant = source_by_key.get(&entry_key).is_some_and(|e| e.constant);
        let needs_character_core = character_referenced_entries.contains(&entry_key);
        let mut added_any = false;

        for &idx in indices {
            let unit = &raw_fg_units[idx];
            if candidates_by_id.contains_key(&unit.unit_id) {
                continue;
            }
            let should_hydrate = is_gameplay_mechanics_unit(unit)
                || (needs_character_core
                    && unit.unit_kind == UnitKind::EntityFacet
                    && unit.facet == "core")
                || (detail_question
                    && unit.unit_kind != UnitKind::SkillDirective
                    && is_compressed_unit(unit));
            if !should_hydrate {
                continue;
            }

            let eval = evaluate_unit_candidate(
                unit,
                entry_rec,
                source_constant,
                entry_specific_keys,
                entry_ambiguous_keys,
                fts_scores,
                query_signals,
                term_idf,
                is_sensual_turn,
            );
            candidates_by_id.insert(unit.unit_id.clone(), eval);
            unit_ids_by_entry
                .entry(entry_key.clone())
                .or_default()
                .push(unit.unit_id.clone());
            added_any = true;
        }

        if added_any && let Some(sibling_ids) = unit_ids_by_entry.get_mut(&entry_key) {
            sibling_ids.sort_by(|a, b| {
                let a_start = candidates_by_id.get(a).map_or(usize::MAX, |c| c.unit.byte_start);
                let b_start = candidates_by_id.get(b).map_or(usize::MAX, |c| c.unit.byte_start);
                a_start.cmp(&b_start).then_with(|| a.cmp(b))
            });
        }
    }

    // On sensual turns OR whenever `plan` contains an admissible non-constant `sensory_craft`
    // unit (e.g. direct specific SFW item invocation), ensure its book's lowest-`uid`
    // `source_constant` sensory_craft charter entry (up to 2 units) is hydrated into
    // `candidates_by_id` for same-book co-admission.
    let mut sensory_books = Vec::<String>::new();
    let mut seen_sensory_books = HashSet::<String>::new();
    for uid in plan
        .selected_skills
        .iter()
        .chain(plan.need_verbatim_spans.iter())
        .chain(plan.selected_world_facts.iter())
        .chain(plan.selected_characters.iter())
        .chain(plan.selected_references.iter())
    {
        if let Some(cand) = candidates_by_id.get(uid)
            && cand.is_sensory_skill()
            && (is_sensual_turn
                || (!cand.source_constant
                    && is_candidate_admissible(cand, is_sensual_turn, query_signals.turn_mode)
                        .is_ok()))
            && seen_sensory_books.insert(cand.unit.book_name.clone())
        {
            sensory_books.push(cand.unit.book_name.clone());
        }
    }

    for book_name in sensory_books {
        let charter_entry_key = raw_units_by_entry
            .iter()
            .filter(|(entry_key, indices)| {
                entry_key.0 == book_name
                    && source_by_key.get(*entry_key).is_some_and(|e| e.constant)
                    && fg_entries.contains_key(*entry_key)
                    && indices
                        .iter()
                        .any(|&idx| is_sensory_skill_unit(&raw_fg_units[idx]))
            })
            .map(|(entry_key, _)| entry_key.clone())
            .min_by_key(|(_, uid)| *uid);

        let Some(charter_entry_key) = charter_entry_key else {
            continue;
        };
        let Some(indices) = raw_units_by_entry.get(&charter_entry_key) else {
            continue;
        };
        let Some(entry_rec) = fg_entries.get(&charter_entry_key) else {
            continue;
        };

        let mut added_any = false;
        for idx in indices
            .iter()
            .copied()
            .filter(|&idx| is_sensory_skill_unit(&raw_fg_units[idx]))
            .take(2)
        {
            let unit = &raw_fg_units[idx];
            if candidates_by_id.contains_key(&unit.unit_id) {
                continue;
            }
            let eval = evaluate_unit_candidate(
                unit,
                entry_rec,
                true,
                entry_specific_keys,
                entry_ambiguous_keys,
                fts_scores,
                query_signals,
                term_idf,
                is_sensual_turn,
            );
            candidates_by_id.insert(unit.unit_id.clone(), eval);
            unit_ids_by_entry
                .entry(charter_entry_key.clone())
                .or_default()
                .push(unit.unit_id.clone());
            added_any = true;
        }

        if added_any && let Some(sibling_ids) = unit_ids_by_entry.get_mut(&charter_entry_key) {
            sibling_ids.sort_by(|a, b| {
                let a_start = candidates_by_id.get(a).map_or(usize::MAX, |c| c.unit.byte_start);
                let b_start = candidates_by_id.get(b).map_or(usize::MAX, |c| c.unit.byte_start);
                a_start.cmp(&b_start).then_with(|| a.cmp(b))
            });
        }
    }
}

fn extract_meaningful_terms(text: &str) -> HashSet<String> {
    let mut terms = HashSet::<String>::new();

    // Extract ASCII alphanumeric words (len >= 2) and CJK contiguous runs.
    let mut ascii_buf = String::new();
    let mut cjk_buf = Vec::<char>::new();

    let flush_ascii = |buf: &mut String, out: &mut HashSet<String>| {
        if buf.len() >= 2 {
            let lower = buf.to_ascii_lowercase();
            if !ASCII_STOP_WORDS.contains(&lower.as_str())
                && !lower.chars().all(|c| c.is_ascii_digit())
            {
                out.insert(lower);
            }
        }
        buf.clear();
    };

    let flush_cjk = |buf: &mut Vec<char>, out: &mut HashSet<String>| {
        if buf.len() >= 2 {
            for n in 2..=4 {
                if buf.len() < n {
                    break;
                }
                for window in buf.windows(n) {
                    let gram: String = window.iter().collect();
                    if !CJK_STOP_NGRAMS.contains(&gram.as_str()) {
                        out.insert(gram);
                    }
                }
            }
        }
        buf.clear();
    };

    for ch in text.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            flush_cjk(&mut cjk_buf, &mut terms);
            ascii_buf.push(ch);
        } else if is_cjk_char(ch) {
            flush_ascii(&mut ascii_buf, &mut terms);
            cjk_buf.push(ch);
        } else {
            flush_ascii(&mut ascii_buf, &mut terms);
            flush_cjk(&mut cjk_buf, &mut terms);
        }
    }
    flush_ascii(&mut ascii_buf, &mut terms);
    flush_cjk(&mut cjk_buf, &mut terms);

    terms
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0x3040..=0x30FF | 0xAC00..=0xD7AF
    )
}

fn contains_cjk(text: &str) -> bool {
    text.chars().any(is_cjk_char)
}

fn build_foreground_key_df<'a>(
    entries: impl Iterator<Item = &'a WorldEntry>,
) -> (HashMap<String, usize>, usize) {
    let mut df = HashMap::<String, usize>::new();
    let mut total = 0usize;
    let mut seen = HashSet::<String>::new();

    for entry in entries {
        total += 1;
        seen.clear();
        for raw_key in &entry.keys {
            for key in split_compound_world_key(raw_key) {
                if key.starts_with('/') {
                    continue;
                }
                seen.insert(key.to_lowercase());
            }
        }
        for key in seen.drain() {
            *df.entry(key).or_insert(0) += 1;
        }
    }
    (df, total)
}

fn literal_key_matches(key: &str, _haystack: &str, haystack_lower: &str) -> bool {
    let needle = key.trim().to_lowercase();
    if needle.is_empty() {
        return false;
    }
    if contains_cjk(&needle) {
        return haystack_lower.contains(&needle);
    }

    // Whole-word match for Latin/numeric keys so `"he"` does not match `"the"`.
    let mut search_from = 0usize;
    while let Some(pos) = haystack_lower[search_from..].find(&needle) {
        let start = search_from + pos;
        let end = start + needle.len();
        let left_ok = haystack_lower[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
        let right_ok = haystack_lower[end..]
            .chars()
            .next()
            .is_none_or(|c| !(c.is_ascii_alphanumeric() || c == '_'));
        if left_ok && right_ok {
            return true;
        }
        search_from = end;
    }
    false
}

fn score_unit_semantic_overlap(
    unit: &CompiledUnit,
    entry: &CompiledEntryRecord,
    signals: &QuerySignals,
    term_idf: &ActiveCorpusTermIdf,
    is_sensual_turn: bool,
) -> (f32, usize) {
    let mut score = 0.0_f32;
    let mut hint_hits = 0usize;
    let allow_history_bonus = match signals.turn_mode {
        TurnContinuityMode::TopicPivot => false,
        TurnContinuityMode::Normal => is_sensual_turn || !is_sensory_skill_unit(unit),
        TurnContinuityMode::Continuation => true,
    };

    // 1. Direct phrase and n-gram matching on `trigger_intents` (highest signal for metaphors
    //    and implicit situational/procedural triggers), IDF-weighted against active corpus.
    let mut intent_score = 0.0_f32;
    for intent in &unit.trigger_intents {
        let trimmed = intent.trim();
        if trimmed.chars().count() < 2 {
            continue;
        }
        let lower = trimmed.to_lowercase();
        if !is_sensual_turn
            && is_sensory_skill_unit(unit)
            && MUNDANE_SENSORY_FALSE_POSITIVE_KEYS
                .iter()
                .any(|k| k.eq_ignore_ascii_case(&lower))
        {
            continue;
        }

        let idf_mult = term_idf.weight(&lower);
        if signals.user_lower.contains(&lower) {
            intent_score += 2.2 * idf_mult;
        } else if allow_history_bonus && signals.history_lower.contains(&lower) {
            intent_score += 0.9 * idf_mult;
        } else {
            let intent_terms = extract_meaningful_terms(trimmed);
            let overlap =
                weighted_term_overlap(&intent_terms, signals, term_idf, allow_history_bonus);
            if overlap > 0.0 {
                intent_score += (overlap * 1.4).min(1.8);
            }
        }
    }
    score += intent_score.min(3.5);

    // 2. Disambiguation hints (aliases, factions, domain context cues).
    // Ignore hints matching or contained in `unit.book_name` so shared book names never
    // falsely corroborate an ambiguous single-char key.
    let book_lower = unit.book_name.trim().to_lowercase();
    let mut hint_score = 0.0_f32;
    for hint in &entry.disambiguation_hints {
        let trimmed = hint.trim();
        if trimmed.chars().count() < 2 || classify_key(trimmed, 1, 1) != KeyQuality::Specific {
            continue;
        }
        let lower = trimmed.to_lowercase();
        if !book_lower.is_empty() && (lower == book_lower || book_lower.contains(&lower)) {
            continue;
        }
        let idf_mult = term_idf.weight(&lower);
        if signals.user_lower.contains(&lower) || signals.anchor_terms.contains(&lower) {
            if idf_mult >= 0.25 {
                hint_hits += 1;
            }
            hint_score += 1.25 * idf_mult;
        } else if allow_history_bonus && signals.history_lower.contains(&lower) {
            if idf_mult >= 0.25 {
                hint_hits += 1;
            }
            hint_score += 0.65 * idf_mult;
        }
    }
    score += hint_score.min(2.5);

    // 3. `activation_condition`, `title`, `compact_text`, and `core_card` n-gram overlap.
    let activation_terms = extract_meaningful_terms(&unit.activation_condition);
    score += (weighted_term_overlap(&activation_terms, signals, term_idf, allow_history_bonus)
        * 1.25)
        .min(2.2);

    let title_terms = extract_meaningful_terms(&unit.title);
    score +=
        (weighted_term_overlap(&title_terms, signals, term_idf, allow_history_bonus) * 1.45)
            .min(2.4);

    let body_terms = extract_meaningful_terms(&unit.compact_text);
    score +=
        (weighted_term_overlap(&body_terms, signals, term_idf, allow_history_bonus) * 0.95)
            .min(2.2);

    if unit.facet == "core" && !entry.core_card.is_empty() {
        let card_terms = extract_meaningful_terms(&entry.core_card);
        score += (weighted_term_overlap(&card_terms, signals, term_idf, allow_history_bonus)
            * 0.75)
            .min(1.5);
    }

    (score, hint_hits)
}

fn weighted_term_overlap(
    target_terms: &HashSet<String>,
    signals: &QuerySignals,
    term_idf: &ActiveCorpusTermIdf,
    allow_history: bool,
) -> f32 {
    if target_terms.is_empty() {
        return 0.0;
    }
    let mut total = 0.0_f32;
    for term in target_terms {
        let len_bonus = if term.chars().count() >= 3 { 1.35 } else { 0.85 };
        let idf_mult = term_idf.weight(term);
        if signals.user_terms.contains(term) {
            total += 0.65 * len_bonus * idf_mult;
        } else if signals.anchor_terms.contains(term) {
            total += 0.55 * len_bonus * idf_mult;
        } else if allow_history && signals.history_terms.contains(term) {
            total += 0.22 * len_bonus * idf_mult;
        }
    }
    total
}

fn apply_multi_facet_entry_convergence(
    candidates_by_id: &mut HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<(String, i64), Vec<String>>,
    query_signals: &QuerySignals,
    term_idf: &ActiveCorpusTermIdf,
) {
    let base_discriminating_terms: Vec<&str> = query_signals
        .user_terms
        .iter()
        .filter(|term| {
            term.chars().count() >= 2
                && term_idf.weight(term) >= 0.35
                && !term.chars().next().is_some_and(is_cjk_hard_function_char)
                && !term.chars().next_back().is_some_and(is_cjk_hard_function_char)
        })
        .map(String::as_str)
        .collect();

    if base_discriminating_terms.len() < 2 {
        return;
    }

    for ((book_name, _uid), sibling_ids) in unit_ids_by_entry {
        if sibling_ids.len() < 2 {
            continue;
        }

        let mut any_uncorroborated_quarantined = false;
        let mut all_sensory = true;
        let mut evidenced_ids = Vec::<String>::new();

        for id in sibling_ids {
            let Some(eval) = candidates_by_id.get(id) else {
                continue;
            };
            if eval.is_quarantined_ambiguous() && eval.corroborating_hint_hits == 0 {
                any_uncorroborated_quarantined = true;
                break;
            }
            if !eval.is_sensory_skill() {
                all_sensory = false;
            }
            if eval.has_reason(CandidateReason::LexicalFts) || eval.lexical_evidence >= 0.85 {
                evidenced_ids.push(id.clone());
            }
        }

        if any_uncorroborated_quarantined || all_sensory || evidenced_ids.len() < 2 {
            continue;
        }

        let book_lower = book_name.trim().to_lowercase();
        let entry_terms: Vec<&str> = base_discriminating_terms
            .iter()
            .copied()
            .filter(|term| {
                book_lower.is_empty()
                    || (*term != book_lower.as_str() && !book_lower.contains(*term))
            })
            .collect();

        if entry_terms.len() < 2 {
            continue;
        }

        // Compute discriminating query terms matched per individual evidenced unit so
        // multi-chunk entries repeating one generic clue cannot earn convergence bonuses.
        let mut unit_matched_terms = Vec::<(String, String, HashSet<&str>)>::new();
        let mut union_terms = HashSet::<&str>::new();

        for id in &evidenced_ids {
            let Some(eval) = candidates_by_id.get(id) else {
                continue;
            };
            let mut unit_haystack =
                String::with_capacity(eval.unit.title.len() + eval.unit.compact_text.len() + 32);
            unit_haystack.push_str(&eval.unit.title);
            unit_haystack.push('\n');
            unit_haystack.push_str(&eval.unit.compact_text);
            unit_haystack.push('\n');
            for intent in &eval.unit.trigger_intents {
                unit_haystack.push_str(intent);
                unit_haystack.push(' ');
            }
            let unit_haystack_lower = unit_haystack.to_lowercase();

            let mut matched = HashSet::<&str>::new();
            for &term in &entry_terms {
                let is_hit = if contains_cjk(term) {
                    unit_haystack_lower.contains(term)
                } else {
                    literal_key_matches(term, "", &unit_haystack_lower)
                };
                if is_hit {
                    matched.insert(term);
                    union_terms.insert(term);
                }
            }
            if !matched.is_empty() {
                unit_matched_terms.push((id.clone(), eval.unit.facet.clone(), matched));
            }
        }

        if union_terms.len() < 2 || unit_matched_terms.len() < 2 {
            continue;
        }

        // Greedily count independent contributors: sort by discriminating hits DESC, then
        // unit_id ASC, counting only units that introduce at least one NEW discriminating term.
        unit_matched_terms.sort_by(|a, b| b.2.len().cmp(&a.2.len()).then_with(|| a.0.cmp(&b.0)));

        let mut covered_terms = HashSet::<&str>::new();
        let mut contributing_ids = Vec::<String>::new();
        let mut contributing_facets = HashSet::<String>::new();
        for (id, facet, matched) in unit_matched_terms {
            if matched.iter().any(|term| !covered_terms.contains(term)) {
                covered_terms.extend(matched);
                contributing_ids.push(id);
                contributing_facets.insert(facet);
            }
        }

        let independent_contributors = contributing_ids.len();
        if independent_contributors < 2 {
            continue;
        }

        let facet_mult = if contributing_facets.len() >= 2 {
            1.0_f32
        } else {
            0.85_f32
        };
        let convergence_bonus = ((((independent_contributors - 1) as f32) * 0.90).min(2.5)
            + ((union_terms.len().saturating_sub(2) as f32) * 0.16).min(0.9))
            * facet_mult;

        let mut boosted_ids = HashSet::<String>::with_capacity(contributing_ids.len() + 1);
        let mut max_evidenced_score = 0.0_f32;
        for id in &contributing_ids {
            if let Some(eval) = candidates_by_id.get_mut(id) {
                eval.score += convergence_bonus;
                eval.multi_facet_converged = true;
                max_evidenced_score = max_evidenced_score.max(eval.score);
                boosted_ids.insert(id.clone());
            }
        }

        let core_id = sibling_ids
            .iter()
            .find(|id| {
                candidates_by_id
                    .get(*id)
                    .is_some_and(|eval| eval.unit.facet == "core")
            })
            .or_else(|| sibling_ids.first())
            .cloned();

        if let Some(core_id) = core_id
            && let Some(eval) = candidates_by_id.get_mut(&core_id)
        {
            if !boosted_ids.contains(&core_id) {
                eval.score += convergence_bonus * 0.92;
            }
            eval.score = eval.score.max(max_evidenced_score * 0.85);
            eval.multi_facet_converged = true;
        }
    }
}

fn build_ppr_graph(
    triples: &[CompiledTriple],
    units: &[CompiledUnit],
    entries: &HashMap<(String, i64), CompiledEntryRecord>,
    source_entries: &HashMap<(String, i64), WorldEntry>,
) -> (Vec<PprEdge>, HashSet<String>) {
    let mut edges = Vec::<PprEdge>::with_capacity(triples.len() * 3 + units.len() * 2);
    let mut entities = HashSet::<String>::new();

    let mut register_entity = |raw: &str| -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let norm = trimmed.to_lowercase();
        if trimmed.chars().count() >= 2 && classify_key(trimmed, 1, 1) == KeyQuality::Specific {
            entities.insert(norm.clone());
        }
        Some(format!("e:{norm}"))
    };

    for triple in triples {
        let Some(subj_node) = register_entity(&triple.subject) else {
            continue;
        };
        let Some(obj_node) = register_entity(&triple.object) else {
            continue;
        };
        let unit_node = format!("u:{}", triple.unit_id);
        let w = if triple.weight.is_finite() && triple.weight > 0.0 {
            triple.weight
        } else {
            0.8
        };

        edges.push(PprEdge {
            src: subj_node.clone(),
            dst: obj_node.clone(),
            weight: w,
        });
        edges.push(PprEdge {
            src: subj_node.clone(),
            dst: unit_node.clone(),
            weight: w * 0.9,
        });
        edges.push(PprEdge {
            src: obj_node,
            dst: unit_node.clone(),
            weight: w * 0.85,
        });
        edges.push(PprEdge {
            src: unit_node,
            dst: subj_node,
            weight: 0.7,
        });
    }

    // Link units to their entry subject, specific trigger intents, and disambiguation hints
    // so multi-unit entries share associative mass cleanly across facets.
    for unit in units {
        let unit_node = format!("u:{}", unit.unit_id);
        let entry_key = (unit.book_name.clone(), unit.uid);

        if let Some(source) = source_entries.get(&entry_key) {
            let subject_label = source
                .comment
                .split("ACU_SKILL_META_START")
                .next()
                .unwrap_or(&source.comment)
                .trim();
            if let Some(subj_node) = register_entity(subject_label) {
                edges.push(PprEdge {
                    src: subj_node.clone(),
                    dst: unit_node.clone(),
                    weight: 0.75,
                });
                edges.push(PprEdge {
                    src: unit_node.clone(),
                    dst: subj_node,
                    weight: 0.65,
                });
            }
        }

        for intent in &unit.trigger_intents {
            let trimmed = intent.trim();
            if trimmed.chars().count() >= 2
                && !SYNTHETIC_FACET_INTENT_LABELS
                    .iter()
                    .any(|label| label.eq_ignore_ascii_case(trimmed))
                && let Some(intent_node) = register_entity(trimmed)
            {
                edges.push(PprEdge {
                    src: intent_node,
                    dst: unit_node.clone(),
                    weight: 0.85,
                });
            }
        }

        if let Some(rec) = entries.get(&entry_key) {
            let book_lower = unit.book_name.trim().to_lowercase();
            for hint in &rec.disambiguation_hints {
                let trimmed = hint.trim();
                let lower = trimmed.to_lowercase();
                if !book_lower.is_empty() && (lower == book_lower || book_lower.contains(&lower)) {
                    continue;
                }
                if trimmed.chars().count() >= 2
                    && let Some(hint_node) = register_entity(trimmed)
                {
                    edges.push(PprEdge {
                        src: hint_node,
                        dst: unit_node.clone(),
                        weight: 0.75,
                    });
                }
            }
        }
    }

    (edges, entities)
}

fn build_ppr_seeds(
    candidates: &HashMap<String, CandidateEval>,
    graph_entities: &HashSet<String>,
    active_anchors: &[String],
    signals: &QuerySignals,
) -> Vec<(String, f32)> {
    let mut seeds = Vec::<(String, f32)>::new();

    // Active conversation anchors.
    for anchor in active_anchors {
        let trimmed = anchor.trim();
        if !trimmed.is_empty() {
            seeds.push((format!("e:{}", trimmed.to_lowercase()), 1.0));
        }
    }

    // Specific entity/intent strings in the graph appearing in user_input or recent history.
    for entity in graph_entities {
        if CJK_STOP_NGRAMS.contains(&entity.as_str()) || ASCII_STOP_WORDS.contains(&entity.as_str())
        {
            continue;
        }
        if signals.user_lower.contains(entity.as_str()) {
            seeds.push((format!("e:{entity}"), 0.95));
        } else if signals.turn_mode != TurnContinuityMode::TopicPivot
            && signals.history_lower.contains(entity.as_str())
        {
            let hist_w = if signals.turn_mode == TurnContinuityMode::Continuation {
                0.65
            } else {
                0.45
            };
            seeds.push((format!("e:{entity}"), hist_w));
        }
    }

    // Top verified ExactKey and strong non-ambiguous lexical/intent unit seeds.
    // Quarantined AmbiguousKey units ONLY seed PPR when corroborated by >= 1 entity hint
    // (never from raw lexical_evidence).
    let mut ranked_units: Vec<(&str, f32)> = candidates
        .values()
        .filter_map(|eval| {
            let seed_w = if eval.has_reason(CandidateReason::ExactKey) {
                1.0
            } else if eval.is_quarantined_ambiguous() {
                if eval.corroborating_hint_hits >= 1 {
                    (0.5 + (eval.corroborating_hint_hits as f32 * 0.15)).min(0.9)
                } else {
                    0.0
                }
            } else if eval.lexical_evidence >= 0.8 {
                (eval.lexical_evidence * 0.45).min(0.95)
            } else {
                0.0
            };
            (seed_w > 0.0).then_some((eval.unit.unit_id.as_str(), seed_w))
        })
        .collect();

    ranked_units.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    for (unit_id, w) in ranked_units.into_iter().take(12) {
        seeds.push((format!("u:{unit_id}"), w));
    }

    seeds
}

fn assemble_candidate_slate(
    candidates: &HashMap<String, CandidateEval>,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    is_sensual_turn: bool,
    turn_mode: TurnContinuityMode,
) -> Vec<CandidateEval> {
    let cmp_eval = |a: &CandidateEval, b: &CandidateEval| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.unit.byte_start.cmp(&b.unit.byte_start))
            .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
    };

    // 1. Reserve up to 6 slots for pinned non-Global `turn_contract` units ahead of optional
    //    core skills, and reserve at least 1 representative unit per `gameplay_mechanics` entry
    //    even with zero keyword hits so implicit novel mechanics are always recognizable.
    let mut pinned_turn_contracts = Vec::<CandidateEval>::new();
    let mut mechanics_by_entry = HashMap::<(String, i64), Vec<CandidateEval>>::new();
    let mut other_core_skills_by_entry = HashMap::<(String, i64), Vec<CandidateEval>>::new();
    let mut sensory_by_entry = HashMap::<(String, i64), Vec<CandidateEval>>::new();
    let mut non_skills_by_entry = HashMap::<(String, i64), Vec<CandidateEval>>::new();

    for eval in candidates.values() {
        let entry_key = (eval.unit.book_name.clone(), eval.unit.uid);
        if is_pinned_turn_contract(&eval.unit, eval.source_constant, book_scope_by_name) {
            pinned_turn_contracts.push(eval.clone());
        } else if is_gameplay_mechanics_unit(&eval.unit) {
            mechanics_by_entry
                .entry(entry_key)
                .or_default()
                .push(eval.clone());
        } else if eval.is_sensory_skill() {
            if eval.score > 0.0 {
                sensory_by_entry
                    .entry(entry_key)
                    .or_default()
                    .push(eval.clone());
            }
        } else if eval.unit.unit_kind == UnitKind::SkillDirective {
            if eval.is_core_book_skill() || eval.score > 0.0 {
                other_core_skills_by_entry
                    .entry(entry_key)
                    .or_default()
                    .push(eval.clone());
            }
        } else if eval.score > 0.0 {
            non_skills_by_entry
                .entry(entry_key)
                .or_default()
                .push(eval.clone());
        }
    }

    pinned_turn_contracts.sort_by(|a, b| {
        let pa = book_scope_by_name
            .get(&a.unit.book_name)
            .map_or(u8::MAX, |s| scope_priority(*s));
        let pb = book_scope_by_name
            .get(&b.unit.book_name)
            .map_or(u8::MAX, |s| scope_priority(*s));
        pa.cmp(&pb)
            .then_with(|| a.unit.book_name.cmp(&b.unit.book_name))
            .then_with(|| a.unit.uid.cmp(&b.unit.uid))
            .then_with(|| a.unit.byte_start.cmp(&b.unit.byte_start))
            .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
    });

    let mut reserved_turn_contracts = pinned_turn_contracts;
    let mut reserved_mechanics = Vec::<CandidateEval>::new();
    let mut overflow_core_skills = Vec::<CandidateEval>::new();

    if reserved_turn_contracts.len() > MAX_TURN_CONTRACT_RESERVED_CANDIDATES {
        let extras = reserved_turn_contracts.split_off(MAX_TURN_CONTRACT_RESERVED_CANDIDATES);
        overflow_core_skills.extend(extras);
    }

    for (_, mut units) in mechanics_by_entry {
        units.sort_by(cmp_eval);
        let mut iter = units.into_iter();
        if let Some(rep) = iter.next() {
            reserved_mechanics.push(rep);
        }
        // Per-entry cap of 2 for gameplay_mechanics (1 reserved + at most 1 overflow;
        // Atomic Rule Closure fetches sibling spans automatically once selected).
        if let Some(second) = iter.next() {
            overflow_core_skills.push(second);
        }
    }
    reserved_mechanics.sort_by(cmp_eval);
    let mechanics_limit = MAX_CORE_SKILL_CANDIDATES
        .saturating_sub(reserved_turn_contracts.len())
        .min(MAX_MECHANICS_RESERVED_CANDIDATES);
    if reserved_mechanics.len() > mechanics_limit {
        let extras = reserved_mechanics.split_off(mechanics_limit);
        overflow_core_skills.extend(extras);
    }

    for (_, mut units) in other_core_skills_by_entry {
        units.sort_by(cmp_eval);
        let cap = if units.first().is_some_and(CandidateEval::is_quarantined_ambiguous) {
            1
        } else {
            2
        };
        overflow_core_skills.extend(units.into_iter().take(cap));
    }
    overflow_core_skills.sort_by(cmp_eval);

    let mut core_skills = reserved_turn_contracts;
    core_skills.extend(reserved_mechanics);
    let remaining_core_slots = MAX_CORE_SKILL_CANDIDATES.saturating_sub(core_skills.len());
    core_skills.extend(overflow_core_skills.into_iter().take(remaining_core_slots));

    // 2. Cap sensory skills (1 per quarantined entry; max 2 on ordinary turns, up to 6 on
    //    sensual turns with up to 4 from the top-scoring sensory book including its charter).
    let mut sensory_pool = Vec::<CandidateEval>::new();
    for (_, mut units) in sensory_by_entry {
        units.sort_by(cmp_eval);
        let cap = if units.first().is_some_and(CandidateEval::is_quarantined_ambiguous) {
            1
        } else {
            2
        };
        sensory_pool.extend(units.into_iter().take(cap));
    }
    sensory_pool.sort_by(|a, b| {
        if !is_sensual_turn {
            is_direct_specific_user_sensory_invocation(b, turn_mode)
                .cmp(&is_direct_specific_user_sensory_invocation(a, turn_mode))
                .then_with(|| cmp_eval(a, b))
        } else {
            cmp_eval(a, b)
        }
    });

    let sensory_skills = if !is_sensual_turn {
        sensory_pool.truncate(MAX_SENSORY_SKILL_CANDIDATES);
        sensory_pool
    } else {
        let top_sensory_book = sensory_pool.first().map(|c| c.unit.book_name.clone());
        let top_book_charter = top_sensory_book.as_ref().and_then(|top_book| {
            candidates
                .values()
                .filter(|c| {
                    &c.unit.book_name == top_book
                        && c.source_constant
                        && c.is_sensory_skill()
                        && !c.is_quarantined_ambiguous()
                })
                .min_by(|a, b| {
                    a.unit
                        .uid
                        .cmp(&b.unit.uid)
                        .then_with(|| a.unit.byte_start.cmp(&b.unit.byte_start))
                        .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
                })
                .cloned()
        });
        let charter_id = top_book_charter.as_ref().map(|c| c.unit.unit_id.as_str());

        let mut selected = Vec::<CandidateEval>::with_capacity(MAX_SENSORY_SKILL_CANDIDATES_SENSUAL);
        let mut per_book_counts = HashMap::<String, usize>::new();
        let mut charter_picked = false;

        for cand in sensory_pool {
            let is_charter = charter_id == Some(cand.unit.unit_id.as_str());
            let pending_reserve = usize::from(charter_id.is_some() && !charter_picked && !is_charter);
            let total_limit = MAX_SENSORY_SKILL_CANDIDATES_SENSUAL.saturating_sub(pending_reserve);
            if selected.len() >= total_limit {
                if is_charter && selected.len() < MAX_SENSORY_SKILL_CANDIDATES_SENSUAL {
                    // Allow the reserved charter slot itself.
                } else {
                    continue;
                }
            }
            let is_top_book = top_sensory_book.as_deref() == Some(cand.unit.book_name.as_str());
            let book_cap = if is_top_book {
                4usize.saturating_sub(pending_reserve)
            } else {
                2
            };
            let count = per_book_counts.entry(cand.unit.book_name.clone()).or_insert(0);
            if *count >= book_cap {
                continue;
            }
            *count += 1;
            if is_charter {
                charter_picked = true;
            }
            selected.push(cand);
            if selected.len() >= MAX_SENSORY_SKILL_CANDIDATES_SENSUAL {
                break;
            }
        }

        if !charter_picked
            && let Some(charter) = top_book_charter
            && selected.len() < MAX_SENSORY_SKILL_CANDIDATES_SENSUAL
        {
            let count = per_book_counts.entry(charter.unit.book_name.clone()).or_insert(0);
            if *count < 4 {
                *count += 1;
                selected.push(charter);
            }
        }

        selected
    };

    // 3. Apply per-entry diversity caps on entity/reference candidates:
    //    - Quarantined ambiguous entry: strictly 1 representative unit per (book_name, uid).
    //    - ExactKey entry: up to 4 units prioritizing `core` + top 3 matched facets.
    //    - Multi-facet direct intent entity hit (2+ directly matched non-core facets + `core`):
    //      up to 3 units preserving `core` + matched facets.
    //    - All other FTS/PPR/prior entries: up to 2 units per (book_name, uid).
    let mut non_skills = Vec::<CandidateEval>::new();
    for (_, mut units) in non_skills_by_entry {
        let is_quarantined = units.first().is_some_and(CandidateEval::is_quarantined_ambiguous);
        let is_exact_key = units.first().is_some_and(|u| u.has_reason(CandidateReason::ExactKey));

        if is_quarantined {
            units.sort_by(|a, b| {
                b.score
                    .total_cmp(&a.score)
                    .then_with(|| (b.unit.facet == "core").cmp(&(a.unit.facet == "core")))
                    .then_with(|| a.unit.byte_start.cmp(&b.unit.byte_start))
                    .then_with(|| a.unit.unit_id.cmp(&b.unit.unit_id))
            });
            if let Some(rep) = units.into_iter().next() {
                non_skills.push(rep);
            }
            continue;
        }

        let strong_non_core_intent_hits = units
            .iter()
            .filter(|u| {
                u.unit.unit_kind == UnitKind::EntityFacet
                    && u.unit.facet != "core"
                    && (u.has_reason(CandidateReason::LexicalFts)
                        || u.has_reason(CandidateReason::IntentOverlap))
                    && u.lexical_evidence >= 1.0
            })
            .count();
        let has_core_unit = units.iter().any(|u| u.unit.facet == "core");
        let is_converged = units.iter().any(|u| u.multi_facet_converged);
        let per_entry_cap = if is_exact_key {
            EXACT_KEY_SLATE_CAP
        } else if is_converged && strong_non_core_intent_hits >= 3 && has_core_unit {
            4
        } else if (strong_non_core_intent_hits >= 2 || is_converged) && has_core_unit {
            3
        } else {
            2
        };

        if is_exact_key {
            units.sort_by(cmp_eval);
            let mut picked = Vec::<CandidateEval>::with_capacity(EXACT_KEY_SLATE_CAP);
            if let Some(core_pos) = units.iter().position(|u| u.unit.facet == "core") {
                picked.push(units.remove(core_pos));
            }
            // Keep up to `EXACT_KEY_SLATE_CAP` total units for ExactKey entries, preferring
            // siblings that also carry direct lexical/FTS/PPR query evidence and capping
            // zero-evidence ExactKey-only siblings to at most 1 so generic faction/org cards
            // (e.g. deck/room specs) cannot crowd out real multi-facet clue matches.
            let mut zero_evidence_siblings = 0usize;
            for u in units {
                if picked.len() >= EXACT_KEY_SLATE_CAP {
                    break;
                }
                let has_query_evidence = u.has_reason(CandidateReason::LexicalFts)
                    || u.lexical_evidence >= 0.45
                    || u.ppr_score >= 0.015;
                if has_query_evidence {
                    picked.push(u);
                } else if zero_evidence_siblings < 1 {
                    zero_evidence_siblings += 1;
                    picked.push(u);
                }
            }
            non_skills.extend(picked);
        } else if per_entry_cap > 2 {
            units.sort_by(cmp_eval);
            let mut picked = Vec::<CandidateEval>::with_capacity(per_entry_cap);
            if let Some(core_pos) = units.iter().position(|u| u.unit.facet == "core") {
                picked.push(units.remove(core_pos));
            }
            for u in units {
                if picked.len() >= per_entry_cap {
                    break;
                }
                picked.push(u);
            }
            non_skills.extend(picked);
        } else {
            units.sort_by(cmp_eval);
            non_skills.extend(units.into_iter().take(2));
        }
    }
    non_skills.sort_by(cmp_eval);

    let skill_count = core_skills.len() + sensory_skills.len();
    let remaining_for_entities = MAX_CANDIDATE_SLATE.saturating_sub(skill_count);
    non_skills.truncate(remaining_for_entities);

    let mut slate = Vec::with_capacity(skill_count + non_skills.len());
    slate.extend(non_skills);
    slate.extend(core_skills);
    slate.extend(sensory_skills);
    slate.sort_by(cmp_eval);
    slate.truncate(MAX_CANDIDATE_SLATE);
    slate
}

fn build_reconstructor_llm_request(
    req: &PlannedWorldContextRequest,
    manifests: &[CompiledBookManifest],
    slate: &[CandidateEval],
) -> CompilerLlmRequest {
    let system_prompt = concat!(
        "你是 WorldCompiler 的 Planned Reconstructor（场景规划重构器）。",
        "你的职责是在把世界书注入写作模型之前做精准筛选、去噪与按需回源。\n",
        "严格遵循以下 4 条规则并仅输出单个紧凑合法 JSON 对象（禁止任何额外说明文字）：\n",
        "1. 【辨识记忆过滤器】\n",
        "   - 严密审查标记为 `AMBIGUOUS_KEY_QUARANTINED` 的候选，主动拦截假阳性（如日常“今年”≠角色“年”、“黑夜/防风”≠角色“黑”、“W”≠干员W、日常“冷雨/鞋子/脱下”≠感官引擎）。\n",
        "   - 将被拦截的假阳性 unit_id 写入紧凑数组 `rejected_false_positives`: [\"unit_id\", ...]。\n",
        "2. 【精准分槽选取】\n",
        "   - `selected_world_facts`: 当前场景真正需要的世界事实/势力/地点 unit_id。\n",
        "   - `selected_characters`: 当前在场、被提及或通过隐喻/联想指向的角色 unit_id。\n",
        "   - `selected_skills`: 适用于本回合的规则/玩法/文风 unit_id。\n",
        "     * 同一非空 `grp` 严格最多选 1 个条目（默认 `skill:sensory_craft` 为同书互斥：跨书只能选 1 本引擎，同书核心总纲与情境模块可协同）！\n",
        "     * `turn_contract` 条目为每回合强制契约（角色锚定/防全知/状态栏/语言规范），默认保留放入 `selected_skills`！\n",
        "     * 当用户行为隐式触发新奇玩法/判定机制（即使未提规则名）时，必须把对应 `gameplay_mechanics` 的 `unit_id` 放入 `selected_skills`！\n",
        "     * 普通日常场景严禁放行无关的 `sensory_craft` 感官刷屏；仅在明确亲密/感官/癖好/玩法场景时，从同一本匹配的感官引擎书中选取其核心总纲 + 对应情境模块（禁止跨书混选竞品感官引擎）！\n",
        "   - `selected_references`: 当前需要查询的百科/参考资料 unit_id。\n",
        "3. 【1-Hop RLM 原子回源 (`need_verbatim_spans`, 最多 6 条)】\n",
        "   - 当用户追问具体细节、编号、铭文、台词、数值、礼服/装备细项或精确规则，且候选带 `COMPRESSED` 或 `raw=<N>t` 显著大于摘要时，把该 `unit_id` 放入 `need_verbatim_spans`。\n",
        "4. 【纯文风合并 (`synthesized_craft_and_rules`)】\n",
        "   - 严禁用 `synthesized_craft_and_rules` 概括、压缩或替代任何 `turn_contract` 或 `gameplay_mechanics` 规则！相关契约与玩法规则必须把 `unit_id` 放进 `selected_skills` 以便原文/完整注入。\n",
        "   - 仅当选中了 2 条及以上纯文风/笔法指令（`prose_style`/`prose_backbone`）且无需回源时，才可将纯文风合并为一段 <=180 tokens 的无冲突指导；其余情况一律留 null。\n",
        "输出 JSON Schema:\n",
        "{\"rejected_false_positives\":[\"unit_id\"],",
        "\"selected_world_facts\":[\"...\"],\"selected_characters\":[\"...\"],",
        "\"selected_skills\":[\"...\"],\"selected_references\":[\"...\"],",
        "\"need_verbatim_spans\":[\"...\"],\"synthesized_craft_and_rules\":null}"
    );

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

    prompt.push_str(&format!("CANDIDATES ({}):\n", slate.len()));
    for eval in slate {
        let grp = if eval.unit.exclusive_group.is_empty() {
            "none"
        } else {
            eval.unit.exclusive_group.as_str()
        };

        let mut flags: Vec<String> = eval
            .reasons
            .iter()
            .map(|r| r.tag().to_string())
            .collect();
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
                !h.is_empty() && (book_lower.is_empty() || (l != book_lower && !book_lower.contains(&l)))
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
        let summary =
            truncate_to_token_budget(&collapse_whitespace(&eval.unit.compact_text), summary_budget);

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

    CompilerLlmRequest {
        system_prompt: system_prompt.to_string(),
        user_prompt: prompt,
        max_tokens: RECONSTRUCTOR_MAX_TOKENS,
        temperature: 0.0,
        json_mode: true,
    }
}

fn parse_reconstructor_plan(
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

    // Ensure any quarantined ambiguous candidate omitted by the LLM is also audited.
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

    Some(ReconstructionPlan {
        selected_world_facts,
        selected_characters,
        selected_skills,
        selected_references,
        need_verbatim_spans,
        synthesized_craft_and_rules,
        rejected_false_positives: rejected,
        reconstructor_rejected_ids,
    })
}

fn plan_deterministically(
    slate: &[CandidateEval],
    is_sensual_turn: bool,
    turn_mode: TurnContinuityMode,
) -> ReconstructionPlan {
    let mut plan = ReconstructionPlan::default();
    let mut admitted_constant_prose_style = false;

    // Relative-relevance floor for pure-local mode (without LLM Reconstructor):
    // when strong ExactKey or multi-facet converged entity hits exist, reject weak
    // boilerplate-overlap bystanders instead of relying on a hard token cap to truncate noise.
    let mut top_non_skill_score = 0.0_f32;
    let mut has_exact_key_non_skill = false;
    for cand in slate {
        if cand.unit.unit_kind == UnitKind::SkillDirective {
            continue;
        }
        if is_candidate_admissible(cand, is_sensual_turn, turn_mode).is_err() {
            continue;
        }
        if cand.has_reason(CandidateReason::ExactKey) {
            has_exact_key_non_skill = true;
        }
        if cand.score.is_finite() {
            top_non_skill_score = top_non_skill_score.max(cand.score);
        }
    }
    let relative_lexical_floor = if has_exact_key_non_skill {
        (top_non_skill_score * 0.62).max(1.5)
    } else if top_non_skill_score >= 2.5 {
        (top_non_skill_score * 0.52).max(1.1)
    } else {
        0.9
    };

    for cand in slate {
        // 1. Ambiguous key quarantine filter: require >=1 entity-specific disambiguation hint
        //    or strong PPR graph promotion from verified seeds (never raw lexical body overlap).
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

        // 2. Sensory craft spam suppression (admits explicit sensual turns OR direct specific
        //    >=3-char user craft invocations while blocking uninvited/mundane sensory noise).
        let direct_sensory_invocation = is_direct_specific_user_sensory_invocation(cand, turn_mode);
        if cand.is_sensory_skill()
            && ((!is_sensual_turn && !direct_sensory_invocation)
                || (cand.lexical_evidence < 1.0 && !cand.has_reason(CandidateReason::ExactKey)))
        {
            plan.rejected_false_positives.push((
                cand.unit.unit_id.clone(),
                "sensory_craft_suppressed_in_ordinary_scene".to_string(),
            ));
            continue;
        }

        // 3. Skill directives: admit matched mechanics/style; exclusive_group competition runs
        //    once atomically post-closure inside `enforce_plan_admission_invariants`.
        if cand.unit.unit_kind == UnitKind::SkillDirective {
            let is_mechanics = is_gameplay_mechanics_unit(&cand.unit);
            let is_prose = matches!(
                cand.unit.domain_slot.as_str(),
                "prose_backbone" | "prose_style"
            );

            let should_admit = if cand.has_reason(CandidateReason::ExactKey)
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

        // 4. Entities and Reference knowledge (relevance-gated, not budget-truncated).
        let strong_lexical = (cand.multi_facet_converged || cand.lexical_evidence >= 0.9)
            && cand.score >= relative_lexical_floor;
        let relevant = cand.has_reason(CandidateReason::ExactKey)
            || strong_lexical
            || cand.ppr_score >= 0.04
            || (cand.source_constant && cand.score >= 0.35);

        if !relevant {
            continue;
        }

        match cand.unit.unit_kind {
            UnitKind::ReferenceFact => plan.selected_references.push(cand.unit.unit_id.clone()),
            UnitKind::EntityFacet => {
                if is_character_unit(cand) {
                    plan.selected_characters.push(cand.unit.unit_id.clone());
                } else {
                    plan.selected_world_facts.push(cand.unit.unit_id.clone());
                }
            }
            UnitKind::SkillDirective => {}
        }
    }

    plan
}

fn is_character_unit(cand: &CandidateEval) -> bool {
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

fn is_direct_specific_user_sensory_invocation(
    cand: &CandidateEval,
    turn_mode: TurnContinuityMode,
) -> bool {
    !cand.source_constant
        && cand.has_reason(CandidateReason::ExactKey)
        && (cand
            .matched_current_user_keys
            .iter()
            .any(|k| k.chars().count() >= 3)
            || (turn_mode == TurnContinuityMode::Continuation
                && cand
                    .matched_cont_prev_user_keys
                    .iter()
                    .any(|k| k.chars().count() >= 3)))
}

fn is_candidate_admissible(
    cand: &CandidateEval,
    is_sensual_turn: bool,
    turn_mode: TurnContinuityMode,
) -> Result<(), (&'static str, &'static str)> {
    if !is_sensual_turn
        && cand.is_sensory_skill()
        && !is_direct_specific_user_sensory_invocation(cand, turn_mode)
    {
        return Err((
            "sensory_craft_suppressed_in_ordinary_scene",
            "sensory_craft_gate_enforced",
        ));
    }

    if cand.is_quarantined_ambiguous() {
        let corroborated = cand.corroborating_hint_hits >= 1
            || cand.ppr_score >= 0.08
            || (is_sensual_turn && cand.is_sensory_skill() && cand.lexical_evidence >= 1.0);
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

    // Native `selected_skills`: retain SkillDirective / turn_contract / gameplay_mechanics here;
    // reroute any misplaced non-skill unit to its canonical non-skill section.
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

    // Non-skill slots: reroute ANY SkillDirective, turn_contract, or gameplay_mechanics unit into
    // `selected_skills` so exclusivity, atomic closure, and rule verbatim fetch always apply.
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

    // Keep natively placed items ahead of rerouted items and deduplicate globally across all slots.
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
fn enforce_plan_admission_invariants(
    plan: &mut ReconstructionPlan,
    candidates: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<(String, i64), Vec<String>>,
    exclusivity_index: &AuthoritativeExclusivityIndex,
    book_scope_by_name: &HashMap<String, WorldBookScope>,
    is_sensual_turn: bool,
    turn_mode: TurnContinuityMode,
    diagnostics: &mut Vec<String>,
) -> (HashSet<String>, HashSet<String>) {
    // (a) Canonical Semantic Slot Routing before promotion, quarantine, exclusivity, closure, and verbatim.
    route_plan_slots_canonically(plan, candidates, diagnostics);

    // (a.5) Safely promote admissible, non-rejected `need_verbatim_spans` that belong to an
    // already-selected admissible entry or carry ExactKey / strong lexical evidence, BEFORE
    // admissibility, closure, and post-closure exclusivity so every security gate still runs.
    promote_admissible_verbatim_spans(plan, candidates, is_sensual_turn, turn_mode, diagnostics);

    // (b) AmbiguousKey quarantine & sensory spam filtering across all 4 vectors.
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
                is_candidate_admissible(cand, is_sensual_turn, turn_mode)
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

    // (b.1) Scope-gated `turn_contract` auto-pinning: ensure every admissible pinned non-Global
    // `turn_contract` unit present in `candidates` is admitted into `plan.selected_skills`
    // before capturing `explicitly_selected_ids` and running exclusivity (so explicit
    // `inclusion_group`s still apply and pinned contracts receive `is_primary_focus = true`).
    let mut auto_admitted_ids = HashSet::<String>::new();
    let mut pinned_contracts: Vec<&CandidateEval> = candidates
        .values()
        .filter(|cand| {
            is_pinned_turn_contract(&cand.unit, cand.source_constant, book_scope_by_name)
                && !global_seen_selected.contains(&cand.unit.unit_id)
                && is_candidate_admissible(cand, is_sensual_turn, turn_mode).is_ok()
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

    // (b.2) Same-book sensory charter co-admission: whenever `plan.selected_skills` already
    // contains an admitted non-constant `sensory_craft` unit from book B (either on an explicit
    // sensual turn or via a direct specific >=3-char SFW user craft invocation), co-admit up to
    // 2 units of book B's lowest-`uid` non-quarantined `source_constant` `sensory_craft` charter
    // entry right alongside it BEFORE exclusivity so book-level exclusivity governs cleanly.
    if let Some((matched_pos, winning_book)) =
        plan.selected_skills.iter().enumerate().find_map(|(pos, uid)| {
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

    // (b.3) Character `core` unit co-pairing: for each distinct entry `(book_name, uid)` that
    // has at least one admitted non-`core` unit in `plan.selected_characters`, co-pair its
    // admissible, non-rejected `facet == "core"` unit right before the first unit of that entry
    // BEFORE capturing `explicitly_selected_ids` and running exclusivity step `(d)`.
    let mut auto_co_paired_core_ids = HashSet::<String>::new();
    let mut char_entries_needing_core = Vec::<(String, i64)>::new();
    let mut seen_char_entries = HashSet::<(String, i64)>::new();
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
                        && is_candidate_admissible(cand, is_sensual_turn, turn_mode).is_ok()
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

    // Capture explicitly selected unit IDs across all 4 slots BEFORE atomic closure expansion
    // so downstream mixed-focus LoD-1 degradation can distinguish user-focused units from
    // closure-pulled peripheral siblings.
    let explicitly_selected_ids: HashSet<String> = plan
        .selected_world_facts
        .iter()
        .chain(plan.selected_characters.iter())
        .chain(plan.selected_skills.iter())
        .chain(plan.selected_references.iter())
        .cloned()
        .collect();

    // (c) Atomic Rule Closure for selected gameplay_mechanics entries (including any unit
    // canonically rerouted from non-skill slots): compact rituals stay whole-entry atomic,
    // while large chaptered rulebooks expand hierarchically around core `u00` + selected module.
    expand_gameplay_mechanics_atomic_closure(
        &mut plan.selected_skills,
        candidates,
        unit_ids_by_entry,
    );

    // (c.5) Enforce `Chat > Persona > Character > Global` scope priority among `turn_contract`
    // units inside `plan.selected_skills` before exclusivity runs, preserving relative order
    // within the same scope so higher-priority contracts always claim any shared explicit
    // `exclusive_group` first regardless of book name order or LLM Reconstructor output order.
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

    // (d) Single unified post-closure atomic-group-aware cross-slot exclusivity decision:
    // evaluates every `gameplay_mechanics` entry atomically across its FULL entry-level
    // `exclusive_group` set before claiming any group, so a losing mechanics entry is dropped
    // completely without poisoning unrelated groups for later candidates.
    enforce_post_closure_atomic_exclusivity(
        plan,
        candidates,
        unit_ids_by_entry,
        exclusivity_index,
        diagnostics,
    );

    // (e) Strict `need_verbatim_spans` filtering against final admitted `selected_*` sets.
    filter_need_verbatim_to_admitted(plan, diagnostics);

    (explicitly_selected_ids, auto_co_paired_core_ids)
}

fn enforce_post_closure_atomic_exclusivity(
    plan: &mut ReconstructionPlan,
    candidates: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<(String, i64), Vec<String>>,
    exclusivity_index: &AuthoritativeExclusivityIndex,
    diagnostics: &mut Vec<String>,
) {
    // 1. Collect each entry's full set of non-empty `exclusive_group`s across all currently
    //    present units in all 4 slots, and identify entries carrying `gameplay_mechanics` units.
    let mut entry_groups = HashMap::<(String, i64), Vec<String>>::new();
    let mut mechanics_entries = HashSet::<(String, i64)>::new();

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

    // For gameplay_mechanics entries (including large chaptered rulebooks and coarse-prefiltered
    // mixed-type entries with unhydrated non-mechanics siblings), union `exclusive_group`s from
    // the full-corpus authoritative entry map AND hydrated siblings so entry-level exclusivity
    // stays strictly atomic regardless of corpus size.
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

    // 2. Walk all 4 slots in priority order (`selected_skills` first). For `gameplay_mechanics`
    //    entries, decide admission atomically on first appearance across ALL groups of the entry
    //    before claiming any group, so a losing mechanics entry is removed completely across all
    //    slots and never poisons unrelated groups.
    let mut claimed_groups = HashMap::<String, (String, i64)>::new();
    let mut mechanics_decisions = HashMap::<(String, i64), bool>::new();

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
    is_sensual_turn: bool,
    turn_mode: TurnContinuityMode,
    diagnostics: &mut Vec<String>,
) {
    if plan.need_verbatim_spans.is_empty() {
        return;
    }

    let rejected_set: HashSet<&str> = plan
        .rejected_false_positives
        .iter()
        .map(|(id, _)| id.as_str())
        .chain(plan.reconstructor_rejected_ids.iter().map(String::as_str))
        .collect();

    let mut already_selected: HashSet<String> = plan
        .selected_world_facts
        .iter()
        .chain(plan.selected_characters.iter())
        .chain(plan.selected_skills.iter())
        .chain(plan.selected_references.iter())
        .cloned()
        .collect();

    let selected_admissible_entries: HashSet<(String, i64)> = already_selected
        .iter()
        .filter_map(|uid| candidates.get(uid))
        .filter(|cand| is_candidate_admissible(cand, is_sensual_turn, turn_mode).is_ok())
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
        if is_candidate_admissible(cand, is_sensual_turn, turn_mode).is_err() {
            continue;
        }

        let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
        let anchored_by_selected_entry = selected_admissible_entries.contains(&entry_key);
        let strongly_evidenced =
            cand.has_reason(CandidateReason::ExactKey) || cand.lexical_evidence >= 1.5;

        if !anchored_by_selected_entry && !strongly_evidenced {
            continue;
        }

        already_selected.insert(uid.clone());
        if is_gameplay_mechanics_unit(&cand.unit)
            || is_turn_contract_unit(&cand.unit)
            || cand.unit.unit_kind == UnitKind::SkillDirective
        {
            plan.selected_skills.push(uid.clone());
        } else {
            match cand.unit.unit_kind {
                UnitKind::ReferenceFact => plan.selected_references.push(uid.clone()),
                UnitKind::EntityFacet if is_character_unit(cand) => {
                    plan.selected_characters.push(uid.clone());
                }
                UnitKind::EntityFacet => plan.selected_world_facts.push(uid.clone()),
                UnitKind::SkillDirective => plan.selected_skills.push(uid.clone()),
            }
        }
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

fn is_compact_atomic_mechanics_entry(
    entry_key: &(String, i64),
    candidates: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<(String, i64), Vec<String>>,
) -> bool {
    let Some(siblings) = unit_ids_by_entry.get(entry_key) else {
        return true;
    };
    let mut count = 0usize;
    let mut total_tokens = 0usize;
    for sib_id in siblings {
        if let Some(cand) = candidates.get(sib_id)
            && is_gameplay_mechanics_unit(&cand.unit)
        {
            count += 1;
            total_tokens = total_tokens.saturating_add(cand.unit.token_count);
        }
    }
    count <= COMPACT_ATOMIC_MECHANICS_MAX_UNITS
        && total_tokens <= COMPACT_ATOMIC_MECHANICS_MAX_TOKENS
}

fn first_mechanics_unit_id_for_entry<'a>(
    entry_key: &(String, i64),
    candidates: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &'a HashMap<(String, i64), Vec<String>>,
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
        let rest = rest.trim_start_matches(|c: char| {
            c.is_whitespace() || matches!(c, '.' | ':' | '-' | '#')
        });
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
    unit_ids_by_entry: &HashMap<(String, i64), Vec<String>>,
) {
    // Collect explicitly selected unit IDs per gameplay_mechanics entry so windowing
    // NEVER drops an explicitly selected unit even when an entry has > 6 units.
    let mut selected_ids_by_entry = HashMap::<(String, i64), HashSet<String>>::new();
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

    let mut expanded = Vec::<String>::with_capacity(selected_skills.len());
    let mut seen_units = HashSet::<String>::new();
    let mut expanded_entries = HashSet::<(String, i64)>::new();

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
                    );

                    let chosen_indices: Vec<usize> = if is_compact {
                        if mechanics_siblings.len() <= MAX_MECHANICS_CLOSURE_UNITS_PER_ENTRY {
                            (0..mechanics_siblings.len()).collect()
                        } else {
                            let selected_set = selected_ids_by_entry.get(&entry_key);
                            let mut selected_positions = Vec::<usize>::new();
                            let mut chosen = Vec::<usize>::new();

                            for (idx, sib_id) in mechanics_siblings.iter().enumerate() {
                                if selected_set.is_some_and(|s| s.contains(*sib_id)) {
                                    selected_positions.push(idx);
                                    chosen.push(idx);
                                }
                            }

                            if chosen.len() < MAX_MECHANICS_CLOSURE_UNITS_PER_ENTRY {
                                let chosen_set: HashSet<usize> = chosen.iter().copied().collect();
                                let mut unselected: Vec<(usize, usize)> = (0..mechanics_siblings
                                    .len())
                                    .filter(|idx| !chosen_set.contains(idx))
                                    .map(|idx| {
                                        let dist = selected_positions
                                            .iter()
                                            .map(|&sel| idx.abs_diff(sel))
                                            .min()
                                            .unwrap_or(idx);
                                        (dist, idx)
                                    })
                                    .collect();
                                unselected.sort_by_key(|&(dist, idx)| (dist, idx));
                                for (_, idx) in unselected {
                                    if chosen.len() >= MAX_MECHANICS_CLOSURE_UNITS_PER_ENTRY {
                                        break;
                                    }
                                    chosen.push(idx);
                                }
                            }

                            chosen.sort_unstable();
                            chosen
                        }
                    } else {
                        // Large chaptered rulebook / multi-module manual (module-level atomic closure):
                        // 1. Group mechanics siblings by `module_scope_key` in order of first
                        //    appearance (each module's unit indices preserve ascending `byte_start`).
                        // 2. Always admit the core module (containing `mechanics_siblings[0]`) and
                        //    EVERY module containing an explicitly selected unit IN FULL so
                        //    `MAX_MECHANICS_CLOSURE_UNITS_PER_ENTRY` never truncates a selected module.
                        // 3. Optionally admit at most 1 extra strongly query-matched module
                        //    (`lexical_evidence >= 1.2`) atomically in full ONLY when it fits within
                        //    `MAX_MECHANICS_CLOSURE_UNITS_PER_ENTRY` (never pulling a partial slice).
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
                            // Core module always contains `mechanics_siblings[0]`.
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
                        for (mod_idx, (_, unit_indices)) in modules.iter().enumerate() {
                            if admitted_modules.contains(&mod_idx) {
                                chosen.extend(unit_indices.iter().copied());
                            }
                        }

                        if chosen.len() < MAX_MECHANICS_CLOSURE_UNITS_PER_ENTRY {
                            let mut extra_modules = Vec::<(f32, usize, usize)>::new();
                            for (mod_idx, (_, unit_indices)) in modules.iter().enumerate() {
                                if admitted_modules.contains(&mod_idx) {
                                    continue;
                                }
                                let mut has_strong_lexical = false;
                                let mut max_score = f32::NEG_INFINITY;
                                for &idx in unit_indices {
                                    if let Some(c) = candidates.get(mechanics_siblings[idx]) {
                                        if c.lexical_evidence >= 1.2 {
                                            has_strong_lexical = true;
                                        }
                                        max_score = max_score.max(c.score);
                                    }
                                }
                                if has_strong_lexical {
                                    let earliest_idx =
                                        unit_indices.first().copied().unwrap_or(usize::MAX);
                                    extra_modules.push((max_score, earliest_idx, mod_idx));
                                }
                            }
                            extra_modules.sort_by(|a, b| {
                                b.0.total_cmp(&a.0)
                                    .then_with(|| a.1.cmp(&b.1))
                                    .then_with(|| a.2.cmp(&b.2))
                            });
                            for (_, _, mod_idx) in extra_modules {
                                let unit_indices = &modules[mod_idx].1;
                                if chosen.len() + unit_indices.len()
                                    <= MAX_MECHANICS_CLOSURE_UNITS_PER_ENTRY
                                {
                                    chosen.extend(unit_indices.iter().copied());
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

fn is_verbatim_detail_question(user_lower: &str) -> bool {
    contains_any_cue(user_lower, VERBATIM_DETAIL_QUESTION_CUES)
}

#[allow(clippy::too_many_arguments)]
fn pick_deterministic_verbatim_targets(
    plan: &ReconstructionPlan,
    candidates: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<(String, i64), Vec<String>>,
    exclusivity_index: &AuthoritativeExclusivityIndex,
    signals: &QuerySignals,
    already_requested: &[String],
    auto_co_paired_core_ids: &HashSet<String>,
    rejected_ids: &HashSet<&str>,
    is_sensual_turn: bool,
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

    let mut selected_entries = HashSet::<(String, i64)>::new();
    let mut used_groups = HashMap::<String, (String, i64)>::new();
    let mut any_selected_compressed = false;
    for uid in &selected_ids {
        if let Some(cand) = candidates.get(*uid) {
            let entry_key = (cand.unit.book_name.clone(), cand.unit.uid);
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
            if !rejected_ids.contains(uid.as_str())
                && !cand.is_quarantined_ambiguous()
                && !cand.is_sensory_skill()
            {
                selected_entries.insert(entry_key);
            }
            if is_compressed_unit(&cand.unit)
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
            selected_pool.into_iter().take(2).map(|(_, id)| id).collect(),
            Vec::new(),
        );
    }

    // Only inspect unselected compressed sibling units when NO selected unit is compressed
    // and nothing has been requested yet (prevents pulling unrelated huge sections when
    // the reconstructor intentionally targeted a specific section).
    if any_selected_compressed || !already.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let mut sibling_pool = Vec::<(f32, String)>::new();
    for entry_key in selected_entries {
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
                    && !is_gameplay_mechanics_unit(&cand.unit)
                    && !cand.is_quarantined_ambiguous()
                    && !cand.is_sensory_skill()
                    && is_candidate_admissible(cand, is_sensual_turn, signals.turn_mode).is_ok()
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

fn is_compressed_unit(unit: &CompiledUnit) -> bool {
    unit.token_count > estimate_tokens_fast(&unit.compact_text) + VERBATIM_COMPRESSION_GAP_TOKENS
}

fn is_compressed_mechanics_unit(unit: &CompiledUnit) -> bool {
    unit.token_count
        > estimate_tokens_fast(&unit.compact_text) + MECHANICS_VERBATIM_COMPRESSION_GAP_TOKENS
}

fn facet_detail_affinity(unit: &CompiledUnit, user_lower: &str) -> f32 {
    let mut boost = 0.0_f32;
    if unit.facet == "outfit"
        && contains_any_cue(user_lower, &["礼服", "衣", "裙", "服装", "着装", "配饰", "outfit"])
    {
        boost += 2.0;
    }
    if unit.facet == "voice" && contains_any_cue(user_lower, &["台词", "原话", "口癖", "quote"]) {
        boost += 2.0;
    }
    if unit.facet == "abilities"
        && contains_any_cue(user_lower, &["武器", "装备", "技能", "编号", "型号", "参数"])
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

fn build_planned_brief_sections(
    plan: &ReconstructionPlan,
    candidates: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<(String, i64), Vec<String>>,
    explicitly_selected_ids: &HashSet<String>,
    verbatim_texts: &HashMap<String, String>,
) -> PlannedBriefSections {
    let mut sections = PlannedBriefSections::default();

    for uid in &plan.selected_world_facts {
        if let Some(item) = build_brief_item(
            uid,
            candidates,
            unit_ids_by_entry,
            explicitly_selected_ids,
            verbatim_texts,
            0.0,
        ) {
            sections.world_facts.push(item);
        }
    }
    let mut char_entry_max_score = HashMap::<(String, i64), f32>::new();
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
            0.0,
        ) {
            sections.reference_notes.push(item);
        }
    }

    // Handle skills with anti-brevity protection:
    // 1. `turn_contract` and `gameplay_mechanics` units are ALWAYS emitted individually
    //    (verbatim when fetched, full compact_text otherwise) and NEVER swallowed by
    //    `synthesized_craft_and_rules`.
    // 2. Non-mechanics/non-contract verbatim skills are emitted individually.
    // 3. Remaining non-verbatim style skills may be merged via `synthesized_craft_and_rules`
    //    ONLY when >= 2 style skills are selected.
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
        } else if verbatim_texts.contains_key(id) {
            style_verbatim_skills.push(id);
        } else {
            style_non_verbatim_skills.push(id);
        }
    }

    for uid in turn_contract_skills {
        if let Some(item) = build_brief_item(
            uid,
            candidates,
            unit_ids_by_entry,
            explicitly_selected_ids,
            verbatim_texts,
            0.65,
        ) {
            sections.scene_craft_and_rules.push(item);
        }
    }

    let mut mechanics_entry_max_score = HashMap::<(String, i64), f32>::new();
    let mut explicit_module_keys_by_entry = HashMap::<(String, i64), HashSet<String>>::new();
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
    let mut mechanics_entry_order = HashMap::<(String, i64), usize>::new();
    for uid in mechanics_skills {
        if let Some(cand) = candidates.get(uid) {
            let key = (cand.unit.book_name.clone(), cand.unit.uid);
            let entry_max = mechanics_entry_max_score
                .get(&key)
                .copied()
                .unwrap_or(cand.score);
            let is_compact =
                is_compact_atomic_mechanics_entry(&key, candidates, unit_ids_by_entry);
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
            0.25,
        ) {
            sections.scene_craft_and_rules.push(item);
        }
    }

    if let Some(ref synthesized) = plan.synthesized_craft_and_rules
        && style_non_verbatim_skills.len() >= 2
        && let Some(first_eval) = candidates.get(style_non_verbatim_skills[0])
    {
        let prov_tags: Vec<String> = style_non_verbatim_skills
            .iter()
            .filter_map(|id| candidates.get(*id))
            .map(|c| format!("{}#{}", c.unit.book_name, c.unit.uid))
            .collect();
        let text = truncate_to_token_budget(synthesized, 220);
        let token_estimate = estimate_tokens_fast(&text);
        sections.scene_craft_and_rules.push(BriefItem {
            unit_id: format!("synthesized:{}", first_eval.unit.unit_id),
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
                0.0,
            ) {
                sections.scene_craft_and_rules.push(item);
            }
        }
    }

    sections
}

fn build_brief_item(
    unit_id: &str,
    candidates: &HashMap<String, CandidateEval>,
    unit_ids_by_entry: &HashMap<(String, i64), Vec<String>>,
    explicitly_selected_ids: &HashSet<String>,
    verbatim_texts: &HashMap<String, String>,
    priority_bonus: f32,
) -> Option<BriefItem> {
    let eval = candidates.get(unit_id)?;
    let has_verbatim = verbatim_texts.contains_key(unit_id);
    let (text, provenance_tag, verbatim_bonus) = if let Some(verbatim) = verbatim_texts.get(unit_id)
    {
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
        if is_compact_atomic_mechanics_entry(&entry_key, candidates, unit_ids_by_entry) {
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

    let fallback_compact_text = has_verbatim.then(|| eval.unit.compact_text.clone());
    let pointer_stub = Some(format!(
        "[索引指针: {} | 可按需展开原文 {}..{}]",
        eval.unit.title, eval.unit.byte_start, eval.unit.byte_end
    ));
    // Derive primary focus purely from user-focus signals (NEVER `has_verbatim`), so
    // closure-pulled verbatim siblings with compact fallbacks can degrade to LoD-1 first
    // while keeping the primary focus unit(s) at LoD-0 verbatim. Turn contracts always
    // receive `is_primary_focus = true`. For mechanics atomic groups, rely on explicit
    // selection and core `u00` rather than entry-wide `ExactKey` or title-inherited
    // lexical overlap so peripheral closure siblings degrade first.
    let is_primary_focus = if is_turn_contract {
        true
    } else if is_mechanics {
        explicitly_selected_ids.contains(unit_id) || is_first_mechanics_unit
    } else {
        explicitly_selected_ids.contains(unit_id)
            || eval.has_reason(CandidateReason::ExactKey)
            || eval.lexical_evidence >= 1.4
            || eval.multi_facet_converged
    };

    Some(BriefItem {
        unit_id: eval.unit.unit_id.clone(),
        source_span: eval.unit.source_span(),
        title: eval.unit.title.clone(),
        text,
        provenance_tag,
        priority: eval.score + priority_bonus + verbatim_bonus,
        token_estimate,
        atomic_group,
        fallback_compact_text,
        pointer_stub,
        is_primary_focus,
    })
}

fn dedup_preserve_order(items: Vec<String>, limit: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(items.len().min(limit));
    for item in items {
        if out.len() >= limit {
            break;
        }
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

fn contains_any_cue(text_lower: &str, cues: &[&str]) -> bool {
    cues.iter().any(|cue| text_lower.contains(cue))
}

fn contains_any_boundary_cue(text_lower: &str, cues: &[&str]) -> bool {
    cues.iter().any(|&cue| {
        if !cue.is_ascii() {
            return text_lower.contains(cue);
        }
        let mut search_from = 0usize;
        while let Some(rel) = text_lower[search_from..].find(cue) {
            let pos = search_from + rel;
            if matches_cue_at(text_lower, pos, cue) {
                return true;
            }
            search_from = pos + cue.len();
        }
        false
    })
}

fn collapse_whitespace(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn safe_response_preview(raw: &str, max_chars: usize) -> String {
    let sanitized = sanitize_text_for_log(raw);
    if sanitized.chars().count() <= max_chars {
        return sanitized;
    }
    let mut out: String = sanitized.chars().take(max_chars.saturating_sub(1)).collect();
    out.push('…');
    out
}
