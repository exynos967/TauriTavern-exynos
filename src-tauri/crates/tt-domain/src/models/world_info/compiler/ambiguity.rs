//! Key ambiguity detection, ACU skill metadata parsing, guarded SQL predicate checks,
//! and semantic role/audience classification for WorldInfo entries.

use std::borrow::Cow;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::ir::{EntryAudience, EntryExecutionPolicy, EntrySemanticRole};
use crate::models::world_info::WorldEntry;
use crate::models::world_info::distill::{estimate_tokens_fast, sha256_hex};

/// Specificity classification of a WorldInfo trigger key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum KeyQuality {
    Specific,
    AmbiguousShort,
    AmbiguousGeneric,
}

/// Structured skill metadata embedded by ACU-style WorldInfo entries via
/// `ACU_SKILL_META_START ... ACU_SKILL_META_END`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcuSkillMeta {
    pub description: String,
    pub trigger_when: String,
}

#[derive(Debug, Deserialize)]
struct RawAcuSkillMeta {
    #[serde(default)]
    description: String,
    #[serde(default, alias = "trigger_when", alias = "triggerWhen")]
    trigger_when: String,
}

const ACU_META_START: &str = "ACU_SKILL_META_START";
const ACU_META_END: &str = "ACU_SKILL_META_END";
const BASE64_BLOB_MIN_RUN: usize = 1500;
const OUTLET_POSITION: i32 = 7;
const MAX_STRUCTURAL_WRAPPER_BYTES: usize = 128;
const COMPACT_TURN_CONSTRAINT_MAX_TOKENS: usize = 260;
const ENTRY_COMPILE_FINGERPRINT_DOMAIN: &[u8] = b"tt_world_entry_compile_fp_v2\0";

const GENERIC_EN_WORDS: &[&str] = &[
    "air",
    "all",
    "an",
    "and",
    "as",
    "at",
    "back",
    "barefoot",
    "battle",
    "be",
    "big",
    "black",
    "blood",
    "blue",
    "body",
    "boy",
    "breath",
    "by",
    "character",
    "city",
    "clothes",
    "clothing",
    "coat",
    "dark",
    "day",
    "death",
    "do",
    "door",
    "dress",
    "earth",
    "enemy",
    "eye",
    "eyes",
    "face",
    "fight",
    "finger",
    "fingers",
    "fire",
    "footsteps",
    "for",
    "friend",
    "from",
    "girl",
    "glove",
    "gloves",
    "go",
    "god",
    "good",
    "hair",
    "hand",
    "hands",
    "have",
    "he",
    "head",
    "heart",
    "high",
    "home",
    "house",
    "in",
    "is",
    "it",
    "jacket",
    "king",
    "life",
    "light",
    "long",
    "look",
    "lord",
    "love",
    "machine",
    "magic",
    "man",
    "master",
    "me",
    "meeting",
    "mind",
    "my",
    "name",
    "new",
    "night",
    "no",
    "of",
    "old",
    "on",
    "one",
    "or",
    "pants",
    "part",
    "people",
    "person",
    "place",
    "player",
    "power",
    "queen",
    "rain",
    "red",
    "room",
    "rule",
    "rules",
    "scarf",
    "scene",
    "shadow",
    "shirt",
    "shoe",
    "shoes",
    "skill",
    "skin",
    "skirt",
    "small",
    "smell",
    "so",
    "sock",
    "socks",
    "sound",
    "status",
    "story",
    "system",
    "temperature",
    "that",
    "the",
    "their",
    "them",
    "they",
    "thing",
    "this",
    "time",
    "to",
    "town",
    "two",
    "up",
    "user",
    "voice",
    "war",
    "water",
    "way",
    "we",
    "weapon",
    "weather",
    "what",
    "when",
    "where",
    "which",
    "white",
    "will",
    "wind",
    "window",
    "with",
    "woman",
    "word",
    "words",
    "work",
    "world",
    "year",
    "your",
];

const GENERIC_ZH_WORDS: &[&str] = &[
    "一切",
    "一起",
    "上午",
    "下午",
    "下雨",
    "世界",
    "东西",
    "人物",
    "今天",
    "但是",
    "关系",
    "冷雨",
    "开始",
    "可以",
    "呼吸",
    "味道",
    "因为",
    "围巾",
    "国家",
    "地方",
    "城市",
    "大家",
    "大人",
    "大陆",
    "天气",
    "头发",
    "女人",
    "外套",
    "好感",
    "如果",
    "学校",
    "学院",
    "孩子",
    "家庭",
    "对话",
    "少女",
    "少年",
    "工作",
    "已经",
    "应该",
    "建筑",
    "心理",
    "情绪",
    "情况",
    "我们",
    "战斗",
    "手指",
    "手套",
    "技能",
    "描写",
    "攻击",
    "故事",
    "文风",
    "方法",
    "方式",
    "明天",
    "时间",
    "时候",
    "晚上",
    "白天",
    "昨天",
    "会议",
    "机械",
    "温度",
    "属性",
    "名字",
    "声音",
    "夜晚",
    "什么",
    "怎么",
    "为什么",
    "所以",
    "自己",
    "你们",
    "他们",
    "这里",
    "那里",
    "过去",
    "未来",
    "现在",
    "日常",
    "生活",
    "状态",
    "主角",
    "玩家",
    "用户",
    "角色",
    "剧情",
    "场景",
    "房间",
    "组织",
    "势力",
    "历史",
    "传说",
    "魔法",
    "能力",
    "武器",
    "装备",
    "物品",
    "道具",
    "防御",
    "眼神",
    "表情",
    "身体",
    "皮肤",
    "光脚",
    "光线",
    "空气",
    "穿好",
    "窗外",
    "脱下",
    "脚步",
    "衣服",
    "袜子",
    "裙子",
    "裤子",
    "皮鞋",
    "鞋子",
    "结束",
    "问题",
    "任务",
    "朋友",
    "敌人",
    "男人",
    "系统",
    "规则",
    "设定",
    "风格",
    "事情",
    "没有",
    "正在",
    "突然",
    "非常",
    "知道",
    "觉得",
    "喜欢",
    "讨厌",
    "需要",
];

/// Common single-character Chinese adjective/state modifiers that combine with a 2-character
/// everyday noun in `GENERIC_ZH_WORDS` (e.g., `"旧皮鞋"`, `"新外套"`, `"湿鞋子"`) without
/// forming a domain-specific term.
const GENERIC_ZH_MODIFIER_PREFIXES: &[char] = &[
    '旧', '新', '黑', '白', '红', '蓝', '绿', '黄', '灰', '大', '小', '长', '短', '湿', '干', '冷',
    '热', '轻', '重', '厚', '薄', '破', '脏',
];

const SKILL_COMMENT_CUES: &[&str] = &[
    // Turn contract & override anchors
    "[强调]",
    "锚定",
    "防全知",
    "防抢话",
    "状态栏",
    "输出契约",
    "语言规范",
    "输出规范",
    "格式要求",
    "行动选项",
    "turn contract",
    "status bar",
    "output contract",
    "contract",
    "override",
    "protocol",
    "directive",
    // Prose & narrative craft
    "文风",
    "笔法",
    "描写",
    "引擎",
    "叙事",
    "反八股",
    "写作",
    "prose",
    "style",
    "writing",
    "narrative",
    "anti-cliche",
    "pacing",
    // Sensory, atmosphere & generic mature craft
    "感官",
    "五感",
    "特写",
    "氛围",
    "nsfw",
    "色情",
    "情色",
    "sensory",
    "tactile",
    "atmosphere",
    // Mechanics, gameplay & rules
    "玩法",
    "规则",
    "铁律",
    "禁忌",
    "判定",
    "检定",
    "机制",
    "骰",
    "结算",
    "分级",
    "体系",
    "战斗系统",
    "回合制",
    "心理模型",
    "mechanics",
    "gameplay",
    "rules",
    "rule",
    "combat system",
    "dice",
    "skill",
];

/// Generic meta-structural words that confirm a procedural skill when paired with
/// content/structural rule signals or global/conditional trigger metadata, preventing
/// false positives on purely descriptive worldbuilding entries (e.g. "轨道防御系统").
const QUALIFIED_SKILL_COMMENT_CUES: &[&str] = &[
    "系统", "战斗", "数值", "视觉", "触觉", "嗅觉", "听觉", "味觉", "combat", "check", "system",
];

const STRONG_SKILL_COMMENT_CUES: &[&str] = &[
    "文风",
    "笔法",
    "描写引擎",
    "感官描写",
    "描写规范",
    "描写指导",
    "叙事美学",
    "叙事规范",
    "反八股",
    "写作指导",
    "写作规范",
    "输出规范",
    "格式要求",
    "防抢话",
    "[强调]",
    "锚定",
    "防全知",
    "状态栏",
    "输出契约",
    "语言规范",
    "行动选项",
    "turn contract",
    "status bar",
    "output contract",
    "override",
    "心理模型",
    "玩法",
    "规则书",
    "铁律",
    "判定规则",
    "检定规则",
    "检定机制",
    "战斗系统",
    "prose style",
    "writing style",
    "writing rule",
    "sensory",
    "anti-cliche",
    "combat system",
    "mechanics",
    "gameplay",
];

const SKILL_BOOK_CUES: &[&str] = &[
    "文风",
    "笔法",
    "描写引擎",
    "引擎",
    "叙事美学",
    "叙事规范",
    "反八股",
    "写作",
    "感官",
    "五感",
    "玩法",
    "规则书",
    "判定",
    "检定",
    "机制",
    "心理模型",
    "nsfw",
    "色情",
    "情色",
    "prose",
    "style",
    "mechanics",
    "gameplay",
    "rulebook",
    "sensory",
    "skills",
];

const SKILL_CONTENT_CUES: &[&str] = &[
    "文风",
    "笔法",
    "描写",
    "引擎",
    "叙事",
    "反八股",
    "规则",
    "铁律",
    "禁忌",
    "玩法",
    "判定",
    "检定",
    "机制",
    "结算",
    "回合制",
    "心理模型",
    "严禁",
    "必须遵循",
    "禁止使用",
    "输出格式",
    "输出契约",
    "状态栏",
    "五感",
    "感官",
    "每楼必须",
    "每次行动结束后",
    "每次输出",
    "绝对禁止人物拥有上帝视角",
    "<combat_system>",
    "先手",
    "prose style",
    "writing style",
    "mechanics",
    "gameplay",
    "do not write",
    "always describe",
    "sensory",
    "skill check",
    "saving throw",
    "combat system",
    "turn contract",
    "output contract",
];

const IMPERATIVE_DIRECTIVE_CUES: &[&str] = &[
    "必须",
    "严禁",
    "禁止",
    "不得",
    "务必",
    "每次",
    "每楼",
    "每回合",
    "一律",
    "强制",
    "不可替",
    "不可擅自",
    "must ",
    "must not",
    "never ",
    "forbid",
    "forbidden",
    "prohibit",
    "mandatory",
    "strictly",
    "always ",
    "do not ",
    "don't ",
    "every turn",
    "each turn",
    "per turn",
];

const REFERENCE_CUES: &[&str] = &[
    "百科",
    "辞典",
    "词典",
    "礼仪",
    "常识",
    "考据",
    "手册",
    "资料",
    "图鉴",
    "年表",
    "编年史",
    "术语",
    "索引",
    "地理志",
    "世界志",
    "风俗",
    "法典",
    "glossary",
    "reference",
    "encyclopedia",
    "almanac",
    "compendium",
    "codex",
    "handbook",
    "manual",
    "etiquette",
    "terminology",
    "chronology",
    "bestiary",
    "gazetteer",
];

const EXPLICIT_ENTITY_PROFILE_HEADER_CUES: &[&str] = &[
    "[角色]",
    "[人物]",
    "人物档案",
    "人物核心档案",
    "角色档案",
    "角色设定",
    "character profile",
    "character_information",
];

/// Explicit declarative worldbuilding/entity category tags used as entry comment prefixes
/// (e.g. `[设定]:...`, `【世界观】：...`, `［武器］：...`, `[lore]: ...`, `设定:...`).
const EXPLICIT_DECLARATIVE_LORE_PREFIX_TAGS: &[&str] = &[
    "设定",
    "世界观",
    "角色",
    "人物",
    "干员",
    "组织",
    "势力",
    "阵营",
    "地点",
    "地区",
    "城市",
    "历史",
    "物品",
    "武器",
    "装备",
    "载具",
    "种族",
    "生物",
    "lore",
    "world",
    "character",
    "faction",
    "location",
    "item",
];

const ENTITY_PROFILE_CUES: &[&str] = &[
    "外貌",
    "性格",
    "服装",
    "语音",
    "背景故事",
    "人际关系",
    "人物档案",
    "人物核心档案",
    "角色设定",
    "立绘",
    "口癖",
    "appearance",
    "personality",
    "outfit",
    "outfits",
    "backstory",
    "relationships",
    "character profile",
    "core_profile",
    "voice_lines",
    "combat_records",
    "character_information",
    "核心身份",
    "基本信息",
    "好感度-爱",
    "摸头台词",
    "主界面台词",
    "技能台词",
    "稀有度",
    "矿石病感染情况",
];

const SENSORY_OR_NSFW_BOOK_CUES: &[&str] = &[
    "感官",
    "五感",
    "描写引擎",
    "nsfw",
    "色情",
    "情色",
    "情欲",
    "成人",
    "肉文",
    "sensory",
    "tactile",
    "atmosphere",
    "erotic",
    "smut",
];

const SENSORY_OR_NSFW_ENTRY_CUES: &[&str] = &[
    "感官",
    "五感",
    "描写引擎",
    "视觉",
    "触觉",
    "嗅觉",
    "气味",
    "氛围",
    "听觉",
    "味觉",
    "特写",
    "质感",
    "nsfw",
    "色情",
    "情色",
    "亲密描写",
    "sensory",
    "tactile",
    "atmosphere",
    "erotic",
];

const SENSORY_CONTENT_CUES: &[&str] = &[
    "感官",
    "五感",
    "视觉",
    "触觉",
    "触感",
    "嗅觉",
    "听觉",
    "味觉",
    "气味",
    "材质",
    "质感",
    "光影",
    "肌理",
    "体温",
    "呼吸节奏",
    "氛围",
    "特写",
    "色情",
    "情色",
    "nsfw",
    "sensory",
    "tactile",
    "scent",
    "texture",
    "atmosphere",
    "erotic",
];

const SENSORY_DEPICT_VERBS: &[&str] = &["描写", "刻画", "描摹", "describe", "depict"];

const MECHANICS_NON_CONTRACT_COMMENT_CUES: &[&str] = &[
    "战斗系统",
    "属性克制",
    "判定规则",
    "检定规则",
    "检定机制",
    "战斗结算",
    "数值规则",
    "玩法规则",
    "玩法机制",
    "骰",
    "回合制",
    "combat system",
    "skill check",
    "dice",
    "mechanics",
];

const MECHANICS_DIRECT_BODY_CUES: &[&str] = &[
    "掷骰",
    "骰子",
    "骰点",
    "检定",
    "先手",
    "回合制",
    "伤害计算",
    "暴击",
    "<combat_system>",
    "roll d",
    "skill check",
    "saving throw",
    "damage roll",
    "hit points",
];

const PROSE_STYLE_NON_CONTRACT_CUES: &[&str] = &[
    "文风",
    "笔法",
    "反八股",
    "叙事美学",
    "prose style",
    "writing style",
    "anti-cliche",
];

const TURN_CONSTRAINT_SUBJECT_CUES: &[&str] = &[
    "回复",
    "回答",
    "输出",
    "叙述",
    "叙事",
    "人称",
    "视角",
    "格式",
    "开头",
    "结尾",
    "文末",
    "旁白",
    "台词",
    "选项",
    "行动建议",
    "状态栏",
    "每楼",
    "每轮",
    "每回合",
    "用户",
    "玩家",
    "上帝视角",
    "抢话",
    "全知",
    "reply",
    "replies",
    "response",
    "responses",
    "output",
    "narration",
    "narrative",
    "perspective",
    "pov",
    "person",
    "format",
    "opening",
    "ending",
    "narrator",
    "dialogue",
    "choices",
    "options",
    "status bar",
    "each turn",
    "every turn",
    "per turn",
    "speak for",
    "act for",
    "for the user",
    "for the player",
];

const TURN_CONSTRAINT_MODAL_CUES: &[&str] = &[
    "必须",
    "严禁",
    "禁止",
    "不得",
    "务必",
    "一律",
    "强制",
    "只能",
    "不可",
    "始终",
    "绝不",
    "绝对不",
    "切忌",
    "不要",
    "must",
    "never",
    "always",
    "forbid",
    "forbidden",
    "prohibit",
    "prohibited",
    "mandatory",
    "do not",
    "don't",
];

const HISTORICAL_LORE_NARRATION_CUES: &[&str] = &[
    "历史",
    "千年",
    "百年",
    "先民",
    "传说",
    "纪元",
    "编年史",
    "年表",
    "地理志",
    "世界志",
    "风俗",
    "history",
    "legend",
    "century",
    "centuries",
    "chronicle",
    "almanac",
];

/// Parses an explicit user-configured [`EntryExecutionPolicy`] override from `entry.decorators`,
/// `entry.comment` (`@@policy:<name>`, case-insensitive), or optional JSON fields
/// `"world_compiler_policy"` / `"worldCompilerPolicy"` inside `entry.extra_raw_json`.
pub fn parse_explicit_execution_policy(entry: &WorldEntry) -> Option<EntryExecutionPolicy> {
    for decorator in &entry.decorators {
        if let Some(policy) = extract_policy_directive_from_text(decorator) {
            return Some(policy);
        }
    }
    if let Some(policy) = extract_policy_directive_from_text(&entry.comment) {
        return Some(policy);
    }
    parse_policy_from_extra_raw_json(&entry.extra_raw_json)
}

fn extract_policy_directive_from_text(text: &str) -> Option<EntryExecutionPolicy> {
    if text.is_empty() {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    let needle = "@@policy:";
    let mut cursor = 0usize;
    while let Some(rel_pos) = lower[cursor..].find(needle) {
        let after_colon = cursor + rel_pos + needle.len();
        let rest = lower[after_colon..].trim_start_matches([' ', '\t']);
        let token_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
            .count();
        if token_len > 0
            && let Some(policy) = EntryExecutionPolicy::try_parse_str(&rest[..token_len])
        {
            return Some(policy);
        }
        cursor = after_colon;
    }
    None
}

fn parse_policy_from_extra_raw_json(raw: &str) -> Option<EntryExecutionPolicy> {
    if raw.is_empty()
        || (!raw.contains("world_compiler_policy") && !raw.contains("worldCompilerPolicy"))
    {
        return None;
    }
    let value: serde_json::Value = serde_json::from_str(raw).ok()?;
    let obj = value.as_object()?;
    let raw_policy = obj
        .get("world_compiler_policy")
        .or_else(|| obj.get("worldCompilerPolicy"))
        .or_else(|| {
            obj.get("extensions")
                .and_then(serde_json::Value::as_object)
                .and_then(|ext| {
                    ext.get("world_compiler_policy")
                        .or_else(|| ext.get("worldCompilerPolicy"))
                })
        })
        .and_then(serde_json::Value::as_str)?;
    EntryExecutionPolicy::try_parse_str(raw_policy)
}

/// Computes a deterministic SHA-256 hex digest over all compilation-relevant fields of `entry`.
///
/// Uses length-prefixed framing and hashes the effective content SHA-256 so lightweight header
/// stubs (`WorldEntryHeader::to_matcher_stub()`, where `content` is empty and `content_sha256`
/// holds the persisted body hash) produce byte-identical fingerprints to full `WorldEntry`
/// records, while still detecting stale in-memory mutations whenever `entry.content` is non-empty.
pub fn compute_entry_compile_fingerprint(entry: &WorldEntry) -> String {
    let mut hasher = Sha256::new();
    hasher.update(ENTRY_COMPILE_FINGERPRINT_DOMAIN);

    let effective_sha256: Cow<'_, str> = if !entry.content.is_empty() {
        Cow::Owned(sha256_hex(&entry.content))
    } else if !entry.content_sha256.is_empty() {
        Cow::Borrowed(entry.content_sha256.as_str())
    } else {
        Cow::Owned(sha256_hex(""))
    };

    hash_fp_str(&mut hasher, &entry.book_name);
    hasher.update(entry.uid.to_le_bytes());
    hash_fp_str(&mut hasher, effective_sha256.as_ref());
    hash_fp_str(&mut hasher, &entry.comment);
    hash_fp_str_slice(&mut hasher, &entry.keys);
    hash_fp_str_slice(&mut hasher, &entry.secondary_keys);
    hash_fp_bool(&mut hasher, entry.selective);
    hasher.update(entry.selective_logic.as_i32().to_le_bytes());
    hash_fp_bool(&mut hasher, entry.constant);
    hash_fp_bool(&mut hasher, entry.disabled);
    hasher.update(entry.position.to_le_bytes());
    hasher.update(entry.depth.to_le_bytes());
    hasher.update(entry.role.to_le_bytes());
    hash_fp_str(&mut hasher, &entry.outlet_name);
    hash_fp_str(&mut hasher, &entry.inclusion_group);
    hash_fp_bool(&mut hasher, entry.group_override);
    hasher.update(entry.group_weight.to_le_bytes());
    hash_fp_opt_bool(&mut hasher, entry.use_group_scoring);
    hash_fp_str_slice(&mut hasher, &entry.decorators);
    match &entry.character_filter {
        None => hasher.update([0u8]),
        Some(filter) => {
            hasher.update([1u8]);
            hash_fp_bool(&mut hasher, filter.is_exclude);
            hash_fp_str_slice(&mut hasher, &filter.names);
            hash_fp_str_slice(&mut hasher, &filter.tags);
        }
    }
    hash_fp_str_slice(&mut hasher, &entry.triggers);
    hash_fp_opt_i32(&mut hasher, entry.scan_depth);
    hash_fp_opt_bool(&mut hasher, entry.case_sensitive);
    hash_fp_opt_bool(&mut hasher, entry.match_whole_words);
    hash_fp_bool(&mut hasher, entry.exclude_recursion);
    hash_fp_bool(&mut hasher, entry.prevent_recursion);
    hasher.update(entry.delay_until_recursion.to_le_bytes());
    hash_fp_opt_i32(&mut hasher, entry.delay);
    hash_fp_opt_i32(&mut hasher, entry.sticky);
    hash_fp_opt_i32(&mut hasher, entry.cooldown);
    hasher.update(entry.probability.to_le_bytes());
    hash_fp_bool(&mut hasher, entry.use_probability);
    hasher.update(entry.match_sources_mask.to_le_bytes());

    if let Some(extra_policy) = parse_policy_from_extra_raw_json(&entry.extra_raw_json) {
        hash_fp_str(&mut hasher, "extra_policy");
        hash_fp_str(&mut hasher, extra_policy.as_str());
    }

    let digest = hasher.finalize();
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn hash_fp_str(hasher: &mut Sha256, value: &str) {
    hasher.update((value.len() as u64).to_le_bytes());
    hasher.update(value.as_bytes());
}

fn hash_fp_str_slice(hasher: &mut Sha256, values: &[String]) {
    hasher.update((values.len() as u64).to_le_bytes());
    for item in values {
        hash_fp_str(hasher, item);
    }
}

fn hash_fp_bool(hasher: &mut Sha256, value: bool) {
    hasher.update([u8::from(value)]);
}

fn hash_fp_opt_bool(hasher: &mut Sha256, value: Option<bool>) {
    match value {
        None => hasher.update([0u8]),
        Some(false) => hasher.update([1u8]),
        Some(true) => hasher.update([2u8]),
    }
}

fn hash_fp_opt_i32(hasher: &mut Sha256, value: Option<i32>) {
    match value {
        None => hasher.update([0u8]),
        Some(v) => {
            hasher.update([1u8]);
            hasher.update(v.to_le_bytes());
        }
    }
}

/// Returns `true` if `content` contains any closed `<% ... %>` EJS tag that is neither a pure
/// EJS comment (`<%# ... %>`) nor pure whitespace inside `<% %>`.
pub fn has_dynamic_ejs_logic(content: &str) -> bool {
    let mut cursor = 0usize;
    while let Some(rel_open) = content[cursor..].find("<%") {
        let after_open = cursor + rel_open + 2;
        let Some(rel_close) = content[after_open..].find("%>") else {
            break;
        };
        let raw_body = &content[after_open..after_open + rel_close];
        cursor = after_open + rel_close + 2;

        if raw_body.starts_with('#') {
            continue;
        }
        if !raw_body.trim().is_empty() {
            return true;
        }
    }
    false
}

/// Splits a single WorldInfo key slot on full-width/Chinese compound separators
/// (`，`, `、`, `；`) while leaving regex literals (e.g. `/foo/i`) untouched.
pub fn split_compound_world_key(raw_key: &str) -> Vec<&str> {
    let trimmed = raw_key.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }
    if parse_regex_literal(trimmed).is_some() {
        return vec![trimmed];
    }
    trimmed
        .split(['，', '、', '；'])
        .map(str::trim)
        .filter(|seg| !seg.is_empty())
        .collect()
}

/// Returns `true` if `term` is an empty/single-character token, a high-frequency generic
/// everyday Chinese or English word (`GENERIC_ZH_WORDS` / `GENERIC_EN_WORDS`), or a 3-character
/// Chinese phrase formed by a common single-character modifier prefix (`GENERIC_ZH_MODIFIER_PREFIXES`)
/// plus a 2-character everyday word in `GENERIC_ZH_WORDS` (e.g., `"旧皮鞋"`, `"新外套"`, `"湿鞋子"`).
pub fn is_generic_everyday_term(term: &str) -> bool {
    let normalized = term.trim().to_lowercase();
    if normalized.is_empty() || normalized.chars().count() <= 1 {
        return true;
    }
    if GENERIC_ZH_WORDS.contains(&normalized.as_str())
        || GENERIC_EN_WORDS.contains(&normalized.as_str())
    {
        return true;
    }
    let mut chars = normalized.chars();
    if let (Some(first), Some(_second), Some(_third), None) =
        (chars.next(), chars.next(), chars.next(), chars.next())
    {
        let suffix = &normalized[first.len_utf8()..];
        if GENERIC_ZH_MODIFIER_PREFIXES.contains(&first) && GENERIC_ZH_WORDS.contains(&suffix) {
            return true;
        }
    }
    false
}

/// Classifies the specificity of a WorldInfo trigger key using lexical properties and corpus DF.
pub fn classify_key(key: &str, corpus_df: usize, total_entries: usize) -> KeyQuality {
    let trimmed = key.trim();
    if trimmed.is_empty() {
        return KeyQuality::AmbiguousShort;
    }

    if let Some((pattern, _flags)) = parse_regex_literal(trimmed) {
        return if is_trivially_broad_regex(pattern) {
            KeyQuality::AmbiguousGeneric
        } else {
            KeyQuality::Specific
        };
    }

    let char_count = trimmed.chars().count();
    if char_count == 1 {
        return KeyQuality::AmbiguousShort;
    }
    if char_count <= 2
        && (trimmed.chars().all(|ch| ch.is_ascii_digit())
            || trimmed
                .chars()
                .all(|ch| ch.is_ascii_punctuation() || ch == '_'))
    {
        return KeyQuality::AmbiguousShort;
    }

    if total_entries >= 10 && corpus_df.saturating_mul(10) >= total_entries.saturating_mul(3) {
        return KeyQuality::AmbiguousGeneric;
    }

    let lower = trimmed.to_lowercase();
    if GENERIC_EN_WORDS.contains(&lower.as_str()) || GENERIC_ZH_WORDS.contains(&trimmed) {
        return KeyQuality::AmbiguousGeneric;
    }

    KeyQuality::Specific
}

/// Strips embedded ACU skill metadata blocks (`<!-- ... ACU_SKILL_META_START ... ACU_SKILL_META_END ... -->`,
/// bare `ACU_SKILL_META_START ... ACU_SKILL_META_END`, or truncated `ACU_SKILL_META_START ...` tails)
/// plus any leftover dangling `<!--` / `-->` markers, collapsing internal whitespace cleanly.
pub fn strip_acu_meta_comment(comment: &str) -> String {
    let mut working = comment.to_string();

    while let Some(start_idx) = working.find(ACU_META_START) {
        let prefix = &working[..start_idx];
        let unclosed_open = prefix
            .rfind("<!--")
            .filter(|&open| !prefix[open + 4..].contains("-->"));
        let remove_start = unclosed_open.unwrap_or(start_idx);
        let after_start = start_idx + ACU_META_START.len();

        if let Some(rel_end) = working[after_start..].find(ACU_META_END) {
            let mut remove_end = after_start + rel_end + ACU_META_END.len();
            if unclosed_open.is_some() {
                if let Some(rel_close) = working[remove_end..].find("-->")
                    && !working[remove_end..remove_end + rel_close].contains("<!--")
                {
                    remove_end += rel_close + 3;
                }
            } else {
                let tail = &working[remove_end..];
                let ws_len = tail.len() - tail.trim_start().len();
                if tail[ws_len..].starts_with("-->") {
                    remove_end += ws_len + 3;
                }
            }
            working.replace_range(remove_start..remove_end, " ");
        } else if unclosed_open.is_some()
            && let Some(rel_close) = working[after_start..].find("-->")
            && !working[after_start..after_start + rel_close].contains("<!--")
        {
            let remove_end = after_start + rel_close + 3;
            working.replace_range(remove_start..remove_end, " ");
        } else {
            working.truncate(remove_start);
            break;
        }
    }

    let without_markers = working.replace("<!--", " ").replace("-->", " ");
    without_markers
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Parses ACU skill metadata JSON embedded after `ACU_SKILL_META_START` (optionally terminated
/// by `ACU_SKILL_META_END`) inside an entry comment.
pub fn parse_acu_skill_meta(comment: &str) -> Option<AcuSkillMeta> {
    let start_idx = comment.find(ACU_META_START)?;
    let after_start = &comment[start_idx + ACU_META_START.len()..];

    let candidate = if let Some(end_idx) = after_start.find(ACU_META_END) {
        after_start[..end_idx].trim()
    } else {
        after_start.trim()
    };

    let brace_idx = candidate.find('{')?;
    let json_slice = &candidate[brace_idx..];

    let parsed: RawAcuSkillMeta = serde_json::Deserializer::from_str(json_slice)
        .into_iter::<RawAcuSkillMeta>()
        .next()?
        .ok()?;

    let description = parsed.description.trim().to_string();
    let trigger_when = parsed.trigger_when.trim().to_string();
    if description.is_empty() && trigger_when.is_empty() {
        return None;
    }

    Some(AcuSkillMeta {
        description,
        trigger_when,
    })
}

/// Detects guarded external SQL predicates (`<if sql=...>`, `<if cond="sql:...">`) or unhandled
/// TavernDB SQL blocks that must not be indexed into static lore units.
pub fn detect_guarded_external_predicate(content: &str) -> Option<String> {
    static SQL_IF_RE: OnceLock<Regex> = OnceLock::new();
    static TAVERNDB_SQL_RE: OnceLock<Regex> = OnceLock::new();

    let sql_if = SQL_IF_RE.get_or_init(|| {
        Regex::new(
            r#"(?i)<\s*if\b[^>]*\b(?:sql\s*=|cond\s*=\s*(?:"[^"]*\bsql\s*:|'[^']*\bsql\s*:))"#,
        )
        .expect("valid static sql_if regex")
    });
    if sql_if.is_match(content) {
        return Some("guarded_sql_if_predicate".to_string());
    }

    let taverndb_sql = TAVERNDB_SQL_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:<\s*(?:taverndb[-_]?)?sql\b|\btaverndb\s*\.\s*(?:sql|query|exec)\s*\(|\{\{\s*sql\s*::)",
        )
        .expect("valid static taverndb_sql regex")
    });
    if taverndb_sql.is_match(content) {
        return Some("unhandled_taverndb_sql_block".to_string());
    }

    None
}

/// Returns `true` if `entry` is an internal plugin/template data blob (ACU template payloads,
/// TavernDB-ACU state entries, or huge contiguous Base64 payloads with negligible prose).
pub fn is_plugin_blob_entry(entry: &WorldEntry) -> bool {
    if entry.comment.contains("__ACU_TEMPLATE_DATA__")
        || entry.content.contains("__ACU_TEMPLATE_DATA__")
    {
        return true;
    }
    if entry.comment.contains("TavernDB-ACU-")
        || entry.content.contains("TavernDB-ACU-")
        || entry.keys.iter().any(|k| k.contains("TavernDB-ACU-"))
    {
        return true;
    }

    has_huge_base64_blob_with_negligible_prose(&entry.content)
}

/// Returns `true` ONLY when `content` is non-empty, short (`<= 128` bytes), and consists
/// purely of 1–2 bare XML/HTML wrapper tags and/or HTML comments with zero non-whitespace
/// prose outside `<...>` tags (e.g. `<nsfw>`, `</nsfw>`, `<system>`, `</lore>`, `<nsfw>\n</nsfw>`).
pub fn is_pure_structural_wrapper_entry(content: &str) -> bool {
    let trimmed = content.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{FEFF}');
    if trimmed.is_empty() || trimmed.len() > MAX_STRUCTURAL_WRAPPER_BYTES {
        return false;
    }

    let mut rest = trimmed;
    let mut item_count = 0usize;

    while !rest.is_empty() {
        if item_count >= 2 {
            return false;
        }

        if let Some(after_comment_open) = rest.strip_prefix("<!--") {
            let Some(rel_end) = after_comment_open.find("-->") else {
                return false;
            };
            rest = after_comment_open[rel_end + 3..].trim_start();
            item_count += 1;
            continue;
        }

        let Some(after_lt) = rest.strip_prefix('<') else {
            return false;
        };
        let Some(gt_pos) = after_lt.find('>') else {
            return false;
        };
        let inside = &after_lt[..gt_pos];
        if inside.contains('<') {
            return false;
        }

        let (is_closing, name_body) = match inside.strip_prefix('/') {
            Some(tail) => (true, tail),
            None => (false, inside),
        };
        let body_trimmed = name_body.trim_end();
        let tag_name = if is_closing {
            body_trimmed
        } else {
            body_trimmed
                .strip_suffix('/')
                .map(str::trim_end)
                .unwrap_or(body_trimmed)
        };

        if !is_valid_bare_wrapper_tag_name(tag_name) {
            return false;
        }

        rest = after_lt[gt_pos + 1..].trim_start();
        item_count += 1;
    }

    (1..=2).contains(&item_count)
}

fn is_valid_bare_wrapper_tag_name(tag_name: &str) -> bool {
    let mut chars = tag_name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !first.is_alphabetic() && first != '_' {
        return false;
    }
    chars.all(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '-' | ':' | '.'))
}

/// Classifies a WorldInfo entry's semantic role, runtime audience, and optional guarded external
/// predicate reason.
pub fn detect_entry_role_and_audience(
    entry: &WorldEntry,
) -> (EntrySemanticRole, EntryAudience, Option<String>) {
    let comment_lower = entry.comment.to_ascii_lowercase();

    // 1. Background MVU updater entries (e.g., `[mvu_update]`, `01_[mvu_update]`).
    if comment_lower.contains("[mvu_update]") {
        return (
            EntrySemanticRole::Executable,
            EntryAudience::BackgroundUpdaterOnly,
            None,
        );
    }

    // 2. System-only scripts, initvar hooks, and plugin data blobs.
    if comment_lower.contains("[mvu_code]")
        || comment_lower.contains("[initvar]")
        || is_plugin_blob_entry(entry)
    {
        return (
            EntrySemanticRole::Executable,
            EntryAudience::SystemOnly,
            None,
        );
    }

    // 3. Disabled entries are non-foreground asset components.
    if entry.disabled {
        return (
            EntrySemanticRole::AssetComponent,
            EntryAudience::SystemOnly,
            None,
        );
    }

    // 4. Pure structural wrapper bookend entries (e.g., `<nsfw>`, `</nsfw>`, `</lore>`).
    if is_pure_structural_wrapper_entry(&entry.content) {
        return (
            EntrySemanticRole::AssetComponent,
            EntryAudience::SystemOnly,
            None,
        );
    }

    // 4.5. Explicit user execution policy override (`@@policy:<name>` or `extra_raw_json`).
    let explicit_policy = parse_explicit_execution_policy(entry);
    if explicit_policy == Some(EntryExecutionPolicy::AssetLibrary) {
        return (
            EntrySemanticRole::AssetComponent,
            EntryAudience::SystemOnly,
            None,
        );
    }

    // 5. Entries guarded by external SQL / TavernDB predicates.
    if let Some(reason) = detect_guarded_external_predicate(&entry.content) {
        return (
            EntrySemanticRole::Executable,
            EntryAudience::Foreground,
            Some(reason),
        );
    }

    if let Some(policy) = explicit_policy {
        let role = match policy {
            EntryExecutionPolicy::MandatoryConstraint
            | EntryExecutionPolicy::MechanicsRule
            | EntryExecutionPolicy::StyleExample => EntrySemanticRole::ProceduralSkill,
            EntryExecutionPolicy::StateRule => EntrySemanticRole::Executable,
            EntryExecutionPolicy::DirectLore | EntryExecutionPolicy::BackgroundLore => {
                EntrySemanticRole::DeclarativeEntity
            }
            EntryExecutionPolicy::AssetLibrary => EntrySemanticRole::AssetComponent,
        };
        return (role, EntryAudience::Foreground, None);
    }

    // 6. Outlet entries (`position == 7`) or pure EJS controller scripts.
    if entry.position == OUTLET_POSITION || is_pure_ejs_controller(&entry.content) {
        return (
            EntrySemanticRole::Executable,
            EntryAudience::Foreground,
            None,
        );
    }

    // 6.5. Compact blue-light behavioral turn constraints (independent of entry title naming).
    if is_compact_behavioral_turn_constraint(entry) {
        return (
            EntrySemanticRole::ProceduralSkill,
            EntryAudience::Foreground,
            None,
        );
    }

    // 7. Procedural skills: ACU skill metadata with explicit `trigger_when` (for non-entity entries)
    // or style/sensory/mechanics directives.
    let cleaned_comment_lower = strip_acu_meta_comment(&entry.comment).to_lowercase();
    let content_lower = entry.content.to_lowercase();
    let book_lower = entry.book_name.to_lowercase();
    let is_entity_profile = if contains_any_cue(&book_lower, SKILL_BOOK_CUES) {
        is_entity_profile_exempt_in_skill_book(entry, &cleaned_comment_lower, &content_lower)
    } else {
        looks_like_entity_profile(&cleaned_comment_lower, &content_lower)
    };
    let has_acu_skill_trigger =
        parse_acu_skill_meta(&entry.comment).is_some_and(|meta| !meta.trigger_when.is_empty());

    if (has_acu_skill_trigger && !is_entity_profile)
        || is_procedural_skill_entry(entry, &book_lower, &cleaned_comment_lower, &content_lower)
    {
        return (
            EntrySemanticRole::ProceduralSkill,
            EntryAudience::Foreground,
            None,
        );
    }

    // 7. Reference knowledge: encyclopedias, glossaries, etiquette, handbooks.
    if is_reference_knowledge_entry(&book_lower, &cleaned_comment_lower, &content_lower) {
        return (
            EntrySemanticRole::ReferenceKnowledge,
            EntryAudience::Foreground,
            None,
        );
    }

    // 8. Default: declarative world/character entity.
    (
        EntrySemanticRole::DeclarativeEntity,
        EntryAudience::Foreground,
        None,
    )
}

fn parse_regex_literal(raw: &str) -> Option<(&str, &str)> {
    if !raw.starts_with('/') || raw.len() < 2 {
        return None;
    }
    let last_slash = raw.rfind('/')?;
    if last_slash == 0 {
        return None;
    }
    let flags = &raw[last_slash + 1..];
    if !flags
        .chars()
        .all(|c| matches!(c, 'g' | 'i' | 'm' | 's' | 'u' | 'y' | 'd'))
    {
        return None;
    }
    Some((&raw[1..last_slash], flags))
}

fn is_trivially_broad_regex(pattern: &str) -> bool {
    let trimmed = pattern.trim();
    if trimmed.is_empty() {
        return true;
    }
    let stripped = trimmed.trim_start_matches('^').trim_end_matches('$').trim();
    if stripped.is_empty() {
        return true;
    }
    if matches!(
        stripped,
        "." | ".*"
            | ".+"
            | ".?"
            | ".*?"
            | ".+?"
            | r"[\s\S]*"
            | r"[\s\S]+"
            | r"[\s\S]*?"
            | r"[\s\S]+?"
            | r"\w+"
            | r"\w*"
            | r"\S+"
            | r"\S*"
            | r"\d+"
            | r"\d*"
    ) {
        return true;
    }
    // Single literal character regex with no anchors or word boundaries (e.g. `/W/i`).
    !stripped.contains('\\') && stripped.chars().count() <= 1
}

fn has_huge_base64_blob_with_negligible_prose(content: &str) -> bool {
    let bytes = content.as_bytes();
    let mut i = 0usize;
    let mut max_run = 0usize;
    let mut huge_b64_bytes = 0usize;

    while i < bytes.len() {
        if is_base64_byte(bytes[i]) {
            let start = i;
            while i < bytes.len() && is_base64_byte(bytes[i]) {
                i += 1;
            }
            let len = i - start;
            if len > max_run {
                max_run = len;
            }
            if len >= BASE64_BLOB_MIN_RUN {
                huge_b64_bytes += len;
            }
        } else {
            i += 1;
        }
    }

    if max_run < BASE64_BLOB_MIN_RUN {
        return false;
    }

    // Measure non-blob residual content to ensure prose is genuinely negligible.
    let residual_bytes = content.len().saturating_sub(huge_b64_bytes);
    let mut prose_chars = 0usize;
    if residual_bytes > 0 {
        let mut cursor = 0usize;
        while cursor < bytes.len() {
            if is_base64_byte(bytes[cursor]) {
                let start = cursor;
                while cursor < bytes.len() && is_base64_byte(bytes[cursor]) {
                    cursor += 1;
                }
                if cursor - start >= BASE64_BLOB_MIN_RUN {
                    continue;
                }
                if let Some(seg) = content.get(start..cursor) {
                    prose_chars += count_prose_chars(seg);
                }
            } else {
                let ch = content[cursor..].chars().next().unwrap_or(' ');
                if is_prose_char(ch) {
                    prose_chars += 1;
                }
                cursor += ch.len_utf8();
            }
        }
    }

    prose_chars <= 240 || prose_chars.saturating_mul(10) <= content.len()
}

fn is_base64_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'-' | b'_')
}

fn count_prose_chars(segment: &str) -> usize {
    segment.chars().filter(|&ch| is_prose_char(ch)).count()
}

fn is_prose_char(ch: char) -> bool {
    ch.is_alphanumeric()
}

fn is_pure_ejs_controller(content: &str) -> bool {
    if !content.contains("<%") || !content.contains("%>") {
        return false;
    }

    let mut code_bytes = 0usize;
    let mut prose_bytes = 0usize;
    let mut cursor = 0usize;
    let mut has_controller_call = false;

    while let Some(rel_open) = content[cursor..].find("<%") {
        let open = cursor + rel_open;
        prose_bytes += non_ws_byte_count(&content[cursor..open]);
        let after_open = open + 2;
        if let Some(rel_close) = content[after_open..].find("%>") {
            let close = after_open + rel_close;
            let block = &content[after_open..close];
            code_bytes += non_ws_byte_count(block);
            let block_lower = block.to_ascii_lowercase();
            if block_lower.contains("getwi(")
                || block_lower.contains("setvar(")
                || block_lower.contains("setlocalvar(")
                || block_lower.contains("triggerslash(")
            {
                has_controller_call = true;
            }
            cursor = close + 2;
        } else {
            // Unclosed `<%` tag; treat remainder as code.
            code_bytes += non_ws_byte_count(&content[after_open..]);
            cursor = content.len();
            break;
        }
    }
    if cursor < content.len() {
        prose_bytes += non_ws_byte_count(&content[cursor..]);
    }

    if code_bytes == 0 {
        return false;
    }
    if prose_bytes <= 40 {
        return true;
    }
    if code_bytes >= prose_bytes.saturating_mul(2) {
        return true;
    }
    has_controller_call && (code_bytes >= prose_bytes || prose_bytes <= 120)
}

fn non_ws_byte_count(text: &str) -> usize {
    text.chars()
        .filter(|c| !c.is_whitespace())
        .map(char::len_utf8)
        .sum()
}

fn has_explicit_entity_profile_header(cleaned_comment_lower: &str, content_lower: &str) -> bool {
    if contains_any_cue(cleaned_comment_lower, EXPLICIT_ENTITY_PROFILE_HEADER_CUES) {
        return true;
    }
    let trimmed_content =
        content_lower.trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\u{FEFF}');
    if trimmed_content.starts_with("<character_information") {
        return true;
    }
    let Some(first_line) = trimmed_content.lines().find(|line| !line.trim().is_empty()) else {
        return false;
    };
    let normalized_header = first_line
        .trim()
        .trim_start_matches(['#', '*', '-', '>', '【', '《', '「'])
        .trim_start();
    EXPLICIT_ENTITY_PROFILE_HEADER_CUES.iter().any(|&cue| {
        let Some(rest) = normalized_header.strip_prefix(cue) else {
            return false;
        };
        if cue.ends_with(']') {
            return true;
        }
        match rest.chars().next() {
            None => true,
            Some(ch) => {
                ch.is_whitespace()
                    || matches!(
                        ch,
                        ':' | '：'
                            | '-'
                            | '—'
                            | '–'
                            | '|'
                            | '/'
                            | '·'
                            | ']'
                            | '】'
                            | '》'
                            | '」'
                            | '>'
                            | '('
                            | '（'
                    )
            }
        }
    })
}

fn is_entity_profile_exempt_in_skill_book(
    entry: &WorldEntry,
    cleaned_comment_lower: &str,
    content_lower: &str,
) -> bool {
    if contains_any_cue(cleaned_comment_lower, EXPLICIT_ENTITY_PROFILE_HEADER_CUES) {
        return true;
    }
    if contains_any_cue(cleaned_comment_lower, STRONG_SKILL_COMMENT_CUES) {
        return false;
    }
    if has_explicit_entity_profile_header(cleaned_comment_lower, content_lower) {
        return true;
    }
    if !looks_like_entity_profile(cleaned_comment_lower, content_lower) {
        return false;
    }
    if contains_any_cue(cleaned_comment_lower, SKILL_COMMENT_CUES)
        || contains_any_cue(cleaned_comment_lower, QUALIFIED_SKILL_COMMENT_CUES)
    {
        return false;
    }
    let (imp_lines, imp_cues) = count_imperative_directive_lines(content_lower);
    let mech_signals = structured_mechanics_signal_count(&entry.content, content_lower);
    let content_skill_hits = count_matching_cues(content_lower, SKILL_CONTENT_CUES);
    content_skill_hits == 0 && imp_lines < 2 && imp_cues < 2 && mech_signals < 2
}

fn looks_like_entity_profile(cleaned_comment_lower: &str, content_lower: &str) -> bool {
    if has_explicit_entity_profile_header(cleaned_comment_lower, content_lower)
        || contains_any_cue(cleaned_comment_lower, ENTITY_PROFILE_CUES)
    {
        return true;
    }
    if has_structured_entity_profile_kv_header(content_lower) {
        return true;
    }
    let mut hits = count_matching_cues(content_lower, ENTITY_PROFILE_CUES);
    // Avoid double-counting `"outfit"` and `"outfits"` as two distinct cues from the same word.
    if content_lower.contains("outfits") {
        hits = hits.saturating_sub(1);
    }
    hits >= 2
}

/// Detects domain-agnostic structured entity profile headers in the opening lines of `content_lower`
/// (e.g. `姓名: ...`, `种族: ...`, `阵营: ...`, `武器: ...`, or inline `【代号】...｜【阵营归属】...`).
fn has_structured_entity_profile_kv_header(content_lower: &str) -> bool {
    let mut slot_mask = 0u16;
    let mut inspected_lines = 0usize;

    for raw_line in content_lower.lines() {
        let trimmed = raw_line
            .trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{FEFF}')
            .trim_start_matches(['-', '*', '•', '·', ' ']);
        if trimmed.is_empty() || trimmed.starts_with('#') || trimmed.starts_with('<') {
            continue;
        }
        inspected_lines += 1;
        if inspected_lines > 12 {
            break;
        }

        for segment in trimmed.split(['｜', '|']) {
            let seg = segment.trim();
            if seg.is_empty() {
                continue;
            }
            if let Some((label, value)) = split_profile_kv_segment(seg)
                && !value.is_empty()
                && label.chars().count() <= 14
                && let Some(slot_bit) = entity_profile_kv_slot_bit(label)
            {
                slot_mask |= slot_bit;
            }
        }
        if slot_mask.count_ones() >= 3 {
            return true;
        }
    }

    slot_mask.count_ones() >= 3
}

fn split_profile_kv_segment(seg: &str) -> Option<(&str, &str)> {
    if let Some(after_open) = seg.strip_prefix('【')
        && let Some(close_idx) = after_open.find('】')
    {
        let label = after_open[..close_idx].trim();
        let value = after_open[close_idx + '】'.len_utf8()..]
            .trim()
            .trim_start_matches([':', '：'])
            .trim();
        if !label.is_empty() {
            return Some((label, value));
        }
    }
    let sep_pos = seg.find(['：', ':'])?;
    let sep_len = seg[sep_pos..].chars().next()?.len_utf8();
    let label = seg[..sep_pos]
        .trim()
        .trim_matches(['[', ']', '【', '】', '*', '`']);
    let value = seg[sep_pos + sep_len..].trim();
    if label.is_empty() {
        None
    } else {
        Some((label, value))
    }
}

fn entity_profile_kv_slot_bit(label_lower: &str) -> Option<u16> {
    if contains_any_cue(
        label_lower,
        &[
            "姓名", "名字", "全名", "名称", "代号", "称号", "name", "codename", "alias",
        ],
    ) {
        return Some(1 << 0);
    }
    if contains_any_cue(
        label_lower,
        &[
            "性别", "年龄", "种族", "物种", "身高", "体重", "体型", "出身", "gender", "age",
            "race", "species", "height",
        ],
    ) {
        return Some(1 << 1);
    }
    if contains_any_cue(
        label_lower,
        &[
            "阵营",
            "势力",
            "所属",
            "归属",
            "组织",
            "faction",
            "affiliation",
            "organization",
        ],
    ) {
        return Some(1 << 2);
    }
    if contains_any_cue(
        label_lower,
        &[
            "职业",
            "定位",
            "身份",
            "职位",
            "头衔",
            "class",
            "occupation",
        ],
    ) {
        return Some(1 << 3);
    }
    if contains_any_cue(
        label_lower,
        &[
            "外貌",
            "外观",
            "相貌",
            "容貌",
            "发色",
            "瞳色",
            "appearance",
            "looks",
        ],
    ) {
        return Some(1 << 4);
    }
    if contains_any_cue(
        label_lower,
        &[
            "性格",
            "性情",
            "个性",
            "习惯",
            "喜好",
            "personality",
            "traits",
        ],
    ) {
        return Some(1 << 5);
    }
    if contains_any_cue(
        label_lower,
        &[
            "服装",
            "服饰",
            "衣着",
            "武器",
            "装备",
            "outfit",
            "attire",
            "weapon",
            "equipment",
        ],
    ) {
        return Some(1 << 6);
    }
    if contains_any_cue(
        label_lower,
        &[
            "背景",
            "经历",
            "履历",
            "身世",
            "backstory",
            "background",
            "biography",
        ],
    ) {
        return Some(1 << 7);
    }
    if contains_any_cue(
        label_lower,
        &[
            "语音",
            "口癖",
            "台词",
            "人际关系",
            "voice",
            "dialogue",
            "relationships",
        ],
    ) {
        return Some(1 << 8);
    }
    None
}

/// Identifies compact blue-light (`constant == true`) behavioral turn constraints purely from
/// structural and linguistic properties, independent of whether the entry comment carries a
/// `[强调]` or other convention-specific title tag.
pub fn is_compact_behavioral_turn_constraint(entry: &WorldEntry) -> bool {
    if !entry.constant || entry.disabled {
        return false;
    }

    let comment_ascii_lower = entry.comment.to_ascii_lowercase();
    if comment_ascii_lower.contains("[mvu_update]")
        || comment_ascii_lower.contains("[mvu_code]")
        || comment_ascii_lower.contains("[initvar]")
        || is_plugin_blob_entry(entry)
        || entry.position == OUTLET_POSITION
    {
        return false;
    }

    let trimmed_content = entry
        .content
        .trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{FEFF}');
    if trimmed_content.is_empty()
        || is_pure_structural_wrapper_entry(&entry.content)
        || detect_guarded_external_predicate(&entry.content).is_some()
        || is_pure_ejs_controller(&entry.content)
    {
        return false;
    }

    if estimate_tokens_fast(trimmed_content) > COMPACT_TURN_CONSTRAINT_MAX_TOKENS {
        return false;
    }

    let cleaned_comment = strip_acu_meta_comment(&entry.comment);
    let cleaned_comment_lower = cleaned_comment.to_lowercase();
    let content_lower = trimmed_content.to_lowercase();
    let book_lower = entry.book_name.to_lowercase();

    if has_explicit_declarative_lore_prefix(&cleaned_comment_lower)
        || looks_like_entity_profile(&cleaned_comment_lower, &content_lower)
    {
        return false;
    }

    // Exclude sensory/NSFW craft modules so sensory packs never leak into turn_contract.
    if contains_any_cue(&book_lower, SENSORY_OR_NSFW_BOOK_CUES)
        || contains_any_cue(&cleaned_comment_lower, SENSORY_OR_NSFW_ENTRY_CUES)
        || is_sensory_craft_directive_body(&content_lower)
    {
        return false;
    }

    // Exclude explicit prose-style charters so style guides (e.g. `文风规范：古韵叙事法16`)
    // fall through to `prose_style` (`style_rule`) instead of being promoted to `turn_contract`.
    if contains_any_cue(&cleaned_comment_lower, PROSE_STYLE_NON_CONTRACT_CUES)
        || contains_any_cue(&book_lower, PROSE_STYLE_NON_CONTRACT_CUES)
    {
        return false;
    }

    // Exclude RPG numeric/dice/multi-section gameplay mechanics rule tables and mechanics books.
    if has_structured_mechanics_pattern(&entry.content, &content_lower)
        || contains_any_cue(&cleaned_comment_lower, MECHANICS_NON_CONTRACT_COMMENT_CUES)
        || contains_any_cue(&book_lower, &["机制书"])
        || contains_any_cue_word_aware(&content_lower, MECHANICS_DIRECT_BODY_CUES)
        || has_multi_section_mechanics_structure(trimmed_content, &content_lower)
    {
        return false;
    }

    // Condition 1: Reply/output/narration/perspective/person/format/turn subject paired with
    // deontic/mandatory modal cue.
    if contains_any_cue_word_aware(&content_lower, TURN_CONSTRAINT_SUBJECT_CUES)
        && contains_any_cue_word_aware(&content_lower, TURN_CONSTRAINT_MODAL_CUES)
    {
        return true;
    }

    // Condition 2: Multiple imperative directive lines without entity-profile, reference,
    // or historical world-lore cues.
    let (imp_lines, _imp_cues) = count_imperative_directive_lines(&content_lower);
    if imp_lines >= 2
        && !is_reference_knowledge_entry(&book_lower, &cleaned_comment_lower, &content_lower)
        && !contains_any_cue(&cleaned_comment_lower, HISTORICAL_LORE_NARRATION_CUES)
        && !contains_any_cue(&content_lower, HISTORICAL_LORE_NARRATION_CUES)
    {
        return true;
    }

    false
}

fn is_sensory_craft_directive_body(content_lower: &str) -> bool {
    let sensory_hits = count_matching_cues(content_lower, SENSORY_CONTENT_CUES);
    if sensory_hits >= 2 {
        return true;
    }
    sensory_hits >= 1 && contains_any_cue_word_aware(content_lower, SENSORY_DEPICT_VERBS)
}

fn has_multi_section_mechanics_structure(content: &str, content_lower: &str) -> bool {
    let heading_count = content
        .lines()
        .filter(|line| {
            let t = line.trim();
            t.starts_with("##") || (t.starts_with('【') && t.contains('】'))
        })
        .count();
    heading_count >= 2 && structured_mechanics_signal_count(content, content_lower) >= 1
}

fn contains_any_cue_word_aware(haystack_lower: &str, cues: &[&str]) -> bool {
    cues.iter()
        .any(|cue| contains_cue_word_aware(haystack_lower, cue))
}

fn contains_cue_word_aware(haystack_lower: &str, cue: &str) -> bool {
    if !cue.is_ascii() {
        return haystack_lower.contains(cue);
    }
    let bytes = haystack_lower.as_bytes();
    let mut start = 0usize;
    while let Some(rel) = haystack_lower[start..].find(cue) {
        let pos = start + rel;
        let end = pos + cue.len();
        let left_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = pos + 1;
    }
    false
}

pub(crate) fn is_entity_profile_entry(entry: &WorldEntry) -> bool {
    let cleaned_comment_lower = strip_acu_meta_comment(&entry.comment).to_lowercase();
    let content_lower = entry.content.to_lowercase();
    looks_like_entity_profile(&cleaned_comment_lower, &content_lower)
}

/// Counts `(matching_lines, distinct_cues)` of domain-agnostic imperative rule directives
/// (`必须`/`严禁`/`禁止`/`不得`/`每次`/`每楼`/`must`/`never`/`forbid`, etc.).
pub(crate) fn count_imperative_directive_lines(content_lower: &str) -> (usize, usize) {
    let mut matching_lines = 0usize;
    for raw_line in content_lower.lines() {
        let trimmed = raw_line.trim();
        if !trimmed.is_empty() && contains_any_cue(trimmed, IMPERATIVE_DIRECTIVE_CUES) {
            matching_lines += 1;
        }
    }
    let distinct_cues = count_matching_cues(content_lower, IMPERATIVE_DIRECTIVE_CUES);
    (matching_lines, distinct_cues)
}

/// Scores domain-agnostic structural mechanics patterns in `content`:
/// dice notation (`1d20`, `1d100`, `2d6`), multi-line numeric/tier/level rows (`层级:`, `Lv.5`,
/// `DC 15`, `AC 18`, `+20%`, `Tier 2`), conditional rule branches (`若...则...`, `On failure:`),
/// and structured Markdown stat/rule tables.
pub(crate) fn structured_mechanics_signal_count(content: &str, content_lower: &str) -> usize {
    static DICE_RE: OnceLock<Regex> = OnceLock::new();
    static STAT_TIER_LINE_RE: OnceLock<Regex> = OnceLock::new();
    static CONDITIONAL_RULE_LINE_RE: OnceLock<Regex> = OnceLock::new();

    let dice_re = DICE_RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[^a-z0-9_])\d{0,2}d(?:4|6|8|10|12|20|100)(?:$|[^a-z0-9_])")
            .expect("valid static dice regex")
    });
    let stat_tier_re = STAT_TIER_LINE_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:\b(?:dc|ac|cr|hp|mp|sp|ap|san|xp|lv\.?)\s*[:=+\-]?\s*\d+|\b(?:tier|rank|stage|level|phase)\s*[:=\-]?\s*(?:\d+|[ivx]+|[sabcdef])\b|(?:层级|等级|等阶|阶级|阶段)\s*[:：]|[+\-]\s*\d+\s*(?:%|点|hp|mp|san|ap|伤害|修正|加成|惩罚|成功率)|第[一二三四五六七八九十\d]+[阶层重级])",
        )
        .expect("valid static stat_tier regex")
    });
    let cond_re = CONDITIONAL_RULE_LINE_RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:(?:若|如果|当|每当).{1,48}(?:则|必须|触发|获得|扣除|损失|降低|提升|进入|判定|检定)|(?:成功|失败|大成功|大失败|暴击|触发条件|结算|惩罚|代价)\s*[:：]|\b(?:if|when|whenever|on\s+(?:a\s+)?(?:success|failure|hit|miss|crit|critical(?:\s+failure|\s+success)?|roll))\b.{0,48}(?:then|must|gain|lose|take|roll|check|suffer|trigger|:))",
        )
        .expect("valid static conditional rule regex")
    });

    let mut signals = 0usize;

    let dice_hits = dice_re.find_iter(content).take(3).count();
    if dice_hits >= 2 {
        signals += 2;
    } else if dice_hits == 1 {
        signals += 1;
    }

    let mut stat_tier_lines = 0usize;
    let mut cond_lines = 0usize;
    let mut table_rows = 0usize;
    let mut has_table_separator = false;

    for raw_line in content_lower.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if stat_tier_re.is_match(trimmed) {
            stat_tier_lines += 1;
        }
        if cond_re.is_match(trimmed) {
            cond_lines += 1;
        }
        if trimmed.starts_with('|') && trimmed.ends_with('|') && trimmed.matches('|').count() >= 3 {
            table_rows += 1;
            if trimmed.contains("---") {
                has_table_separator = true;
            }
        }
    }

    if stat_tier_lines >= 2 {
        signals += 2;
    } else if stat_tier_lines == 1 {
        signals += 1;
    }

    if cond_lines >= 2 {
        signals += 2;
    } else if cond_lines == 1 {
        signals += 1;
    }

    if table_rows >= 3
        && has_table_separator
        && (stat_tier_lines >= 1 || cond_lines >= 1 || dice_hits >= 1)
    {
        signals += 1;
    }

    signals
}

pub(crate) fn has_structured_mechanics_pattern(content: &str, content_lower: &str) -> bool {
    structured_mechanics_signal_count(content, content_lower) >= 2
}

/// Returns `true` when `cleaned_comment_lower` starts with an explicit declarative lore/entity
/// category prefix such as `[设定]:...`, `［世界观］：...`, `【武器】：...`, `[lore]: ...`,
/// or a bare `tag:` / `tag：` prefix (optionally preceded by a numeric index like `01_`).
pub(crate) fn has_explicit_declarative_lore_prefix(cleaned_comment_lower: &str) -> bool {
    let trimmed =
        cleaned_comment_lower.trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\u{FEFF}');
    if trimmed.is_empty() {
        return false;
    }

    let candidate = strip_optional_numeric_index_prefix(trimmed);

    for (open, close) in [('[', ']'), ('［', '］'), ('【', '】')] {
        if let Some(after_open) = candidate.strip_prefix(open)
            && let Some(close_idx) = after_open.find(close)
        {
            let inside = after_open[..close_idx].trim();
            return EXPLICIT_DECLARATIVE_LORE_PREFIX_TAGS.contains(&inside)
                || matches_declarative_lore_tag_with_colon(inside);
        }
    }

    matches_declarative_lore_tag_with_colon(candidate)
}

fn strip_optional_numeric_index_prefix(text: &str) -> &str {
    let digit_end = text
        .find(|ch: char| !ch.is_ascii_digit())
        .unwrap_or(text.len());
    if digit_end == 0 {
        return text;
    }
    let after_digits = &text[digit_end..];
    if let Some(first) = after_digits.chars().next()
        && (first.is_whitespace() || matches!(first, '_' | '-' | '.' | '、'))
    {
        return after_digits[first.len_utf8()..].trim_start();
    }
    text
}

fn matches_declarative_lore_tag_with_colon(text: &str) -> bool {
    EXPLICIT_DECLARATIVE_LORE_PREFIX_TAGS.iter().any(|&tag| {
        text.strip_prefix(tag).is_some_and(|rest| {
            let rest_trimmed = rest.trim_start();
            rest_trimmed.starts_with(':') || rest_trimmed.starts_with('：')
        })
    })
}

fn has_high_density_imperative_directives(
    content_lower: &str,
    imp_lines: usize,
    imp_cues: usize,
) -> bool {
    if imp_lines < 3 || imp_cues < 3 {
        return false;
    }
    let non_empty_lines = content_lower
        .lines()
        .filter(|line| !line.trim().is_empty())
        .count();
    non_empty_lines > 0 && imp_lines.saturating_mul(2) >= non_empty_lines
}

fn is_procedural_skill_entry(
    entry: &WorldEntry,
    book_lower: &str,
    cleaned_comment_lower: &str,
    content_lower: &str,
) -> bool {
    if contains_any_cue(book_lower, SKILL_BOOK_CUES) {
        return !is_entity_profile_exempt_in_skill_book(
            entry,
            cleaned_comment_lower,
            content_lower,
        );
    }

    if looks_like_entity_profile(cleaned_comment_lower, content_lower) {
        if has_explicit_entity_profile_header(cleaned_comment_lower, content_lower) {
            return false;
        }
        return contains_any_cue(cleaned_comment_lower, STRONG_SKILL_COMMENT_CUES);
    }

    if contains_any_cue(cleaned_comment_lower, SKILL_COMMENT_CUES) {
        return true;
    }

    let (imp_lines, imp_cues) = count_imperative_directive_lines(content_lower);
    let mech_signals = structured_mechanics_signal_count(&entry.content, content_lower);
    let content_skill_hits = count_matching_cues(content_lower, SKILL_CONTENT_CUES);
    let is_global_directive_meta = entry.constant || (!entry.selective && entry.keys.is_empty());
    let has_selective_condition = entry.selective && !entry.secondary_keys.is_empty();

    if has_explicit_declarative_lore_prefix(cleaned_comment_lower)
        || contains_any_cue(cleaned_comment_lower, REFERENCE_CUES)
    {
        // Explicit declarative lore entries (e.g. `[设定]:泰拉个体武器`) and reference
        // encyclopedias (e.g. `武器大百科`, `仪式百科`, `怪物图鉴`, `历史辞典`, `世界志`) must
        // not be promoted to ProceduralSkill merely because body prose happens to mention weak
        // content cues like `"描写"` / `"文风"` or occasional in-universe constraints; only
        // structured mechanics tables, qualified system/mechanics titles with rule signals, or
        // high-density imperative directive blocks qualify.
        if contains_any_cue(cleaned_comment_lower, QUALIFIED_SKILL_COMMENT_CUES)
            && (mech_signals >= 1 || imp_lines >= 2 || imp_cues >= 2)
        {
            return true;
        }
        if mech_signals >= 2 {
            return true;
        }
        return has_high_density_imperative_directives(content_lower, imp_lines, imp_cues);
    }

    if contains_any_cue(cleaned_comment_lower, QUALIFIED_SKILL_COMMENT_CUES)
        && (content_skill_hits >= 1
            || imp_cues >= 1
            || mech_signals >= 1
            || is_global_directive_meta
            || has_selective_condition)
    {
        return true;
    }

    if mech_signals >= 2 {
        return true;
    }
    if imp_lines >= 3 || (imp_lines >= 2 && imp_cues >= 2) || imp_cues >= 3 {
        return true;
    }
    if (is_global_directive_meta || has_selective_condition)
        && (imp_lines >= 2
            || imp_cues >= 2
            || (imp_cues >= 1 && (mech_signals >= 1 || content_skill_hits >= 1)))
    {
        return true;
    }

    content_skill_hits >= 2
}

fn is_reference_knowledge_entry(
    book_lower: &str,
    cleaned_comment_lower: &str,
    content_lower: &str,
) -> bool {
    if looks_like_entity_profile(cleaned_comment_lower, content_lower) {
        return false;
    }

    if contains_any_cue(cleaned_comment_lower, REFERENCE_CUES) {
        return true;
    }

    if contains_any_cue(book_lower, REFERENCE_CUES) {
        return true;
    }

    count_matching_cues(content_lower, REFERENCE_CUES) >= 2
}

fn contains_any_cue(haystack_lower: &str, cues: &[&str]) -> bool {
    cues.iter().any(|cue| haystack_lower.contains(cue))
}

fn count_matching_cues(haystack_lower: &str, cues: &[&str]) -> usize {
    cues.iter()
        .filter(|&&cue| haystack_lower.contains(cue))
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_entry(comment: &str, content: &str) -> WorldEntry {
        let mut entry = WorldEntry::new_default("明日方舟", 1, 1_000);
        entry.comment = comment.to_string();
        entry.content = content.to_string();
        entry
    }

    #[test]
    fn classify_key_flags_arknights_short_keys_and_high_df_generic_keys() {
        // Arknights single-char CJK / ASCII / 2-digit numeric keys.
        for short_key in ["W", "年", "黑", "令", "空", "余", "易", "_", "22", "7"] {
            assert_eq!(
                classify_key(short_key, 1, 50),
                KeyQuality::AmbiguousShort,
                "expected AmbiguousShort for {short_key}"
            );
        }

        // Common generic words or high document frequency (>= 30% over >= 10 entries).
        assert_eq!(classify_key("世界", 1, 50), KeyQuality::AmbiguousGeneric);
        assert_eq!(classify_key("system", 1, 50), KeyQuality::AmbiguousGeneric);
        assert_eq!(classify_key("罗德岛", 4, 10), KeyQuality::AmbiguousGeneric);

        // Specific entity names & meaningful regexes.
        assert_eq!(classify_key("罗德岛", 1, 50), KeyQuality::Specific);
        assert_eq!(classify_key("阿米娅", 1, 50), KeyQuality::Specific);
        assert_eq!(classify_key("拉菲", 1, 50), KeyQuality::Specific);
        assert_eq!(classify_key(r"/\bW\b/", 1, 50), KeyQuality::Specific);
        assert_eq!(classify_key("/拉菲|Laffey/i", 1, 50), KeyQuality::Specific);

        // Trivially broad regex keys.
        assert_eq!(classify_key("/.*/", 1, 50), KeyQuality::AmbiguousGeneric);
        assert_eq!(classify_key("/.+/s", 1, 50), KeyQuality::AmbiguousGeneric);
        assert_eq!(classify_key("/W/i", 1, 50), KeyQuality::AmbiguousGeneric);
    }

    #[test]
    fn parse_acu_skill_meta_handles_delimited_and_trailing_json() {
        let with_end = r#"感官描写技能 ACU_SKILL_META_START {"description":"强化五感与环境光影细节","trigger_when":"进入新场景或需要氛围描写时"} ACU_SKILL_META_END"#;
        let parsed = parse_acu_skill_meta(with_end).expect("should parse delimited meta");
        assert_eq!(parsed.description, "强化五感与环境光影细节");
        assert_eq!(parsed.trigger_when, "进入新场景或需要氛围描写时");

        let without_end = r#"ACU_SKILL_META_START {"description":"Prose polish","triggerWhen":"Dialogue heavy scenes"} // trailing note"#;
        let parsed2 = parse_acu_skill_meta(without_end).expect("should parse trailing JSON");
        assert_eq!(parsed2.description, "Prose polish");
        assert_eq!(parsed2.trigger_when, "Dialogue heavy scenes");

        assert_eq!(parse_acu_skill_meta("普通条目注释"), None);
    }

    #[test]
    fn detect_guarded_external_predicate_catches_sql_if_and_taverndb_blocks() {
        assert!(
            detect_guarded_external_predicate(
                r#"<if sql="SELECT hp FROM party WHERE hp > 0">ok</if>"#
            )
            .is_some()
        );
        assert!(
            detect_guarded_external_predicate(r#"<IF  SQL = 'SELECT 1'>secret</IF>"#).is_some()
        );
        assert_eq!(
            detect_guarded_external_predicate(
                r#"<if cond="sql:SELECT EXISTS(SELECT 1 FROM isekai_character_state WHERE name='Anon')">剧情</if>"#
            ),
            Some("guarded_sql_if_predicate".to_string())
        );
        assert_eq!(
            detect_guarded_external_predicate(r#"<IF cond = 'sql:SELECT 1 FROM flags'>分支</IF>"#),
            Some("guarded_sql_if_predicate".to_string())
        );
        assert!(detect_guarded_external_predicate("<sql>SELECT * FROM inventory</sql>").is_some());
        assert!(
            detect_guarded_external_predicate("TavernDB.query('SELECT name FROM npcs')").is_some()
        );
        assert_eq!(
            detect_guarded_external_predicate("<if condition='true'>普通剧情</if>"),
            None
        );
    }

    #[test]
    fn role_and_audience_classification_covers_mvu_blobs_ejs_skills_and_entities() {
        let mut mvu_update = sample_entry("01_[mvu_update] 状态更新", "更新好感度变量");
        mvu_update.disabled = true;
        assert_eq!(
            detect_entry_role_and_audience(&mvu_update),
            (
                EntrySemanticRole::Executable,
                EntryAudience::BackgroundUpdaterOnly,
                None
            )
        );

        let mvu_code = sample_entry("[mvu_code] 初始化脚本", "<% setvar('hp', 100); %>");
        assert_eq!(
            detect_entry_role_and_audience(&mvu_code),
            (
                EntrySemanticRole::Executable,
                EntryAudience::SystemOnly,
                None
            )
        );

        let initvar = sample_entry("[initvar] 默认变量", "{}");
        assert_eq!(
            detect_entry_role_and_audience(&initvar),
            (
                EntrySemanticRole::Executable,
                EntryAudience::SystemOnly,
                None
            )
        );

        let acu_blob = sample_entry("__ACU_TEMPLATE_DATA__", r#"{"version":1}"#);
        assert!(is_plugin_blob_entry(&acu_blob));
        assert_eq!(
            detect_entry_role_and_audience(&acu_blob),
            (
                EntrySemanticRole::Executable,
                EntryAudience::SystemOnly,
                None
            )
        );

        let b64_payload = "A".repeat(1800);
        let b64_entry = sample_entry("内嵌图标", &format!("data:image/png;base64,{b64_payload}"));
        assert!(is_plugin_blob_entry(&b64_entry));
        assert_eq!(
            detect_entry_role_and_audience(&b64_entry),
            (
                EntrySemanticRole::Executable,
                EntryAudience::SystemOnly,
                None
            )
        );

        let mut disabled_asset = sample_entry("备用设定草稿", "这是一段暂未启用的草稿");
        disabled_asset.disabled = true;
        assert_eq!(
            detect_entry_role_and_audience(&disabled_asset),
            (
                EntrySemanticRole::AssetComponent,
                EntryAudience::SystemOnly,
                None
            )
        );

        let sql_entry = sample_entry(
            "动态任务",
            r#"<if sql="SELECT count(*) FROM quests">触发隐藏支线</if>"#,
        );
        let (role, audience, reason) = detect_entry_role_and_audience(&sql_entry);
        assert_eq!(role, EntrySemanticRole::Executable);
        assert_eq!(audience, EntryAudience::Foreground);
        assert!(reason.is_some());

        let mut outlet = sample_entry("动态输出槽", "普通内容");
        outlet.position = 7;
        assert_eq!(
            detect_entry_role_and_audience(&outlet),
            (
                EntrySemanticRole::Executable,
                EntryAudience::Foreground,
                None
            )
        );

        let ejs_ctrl = sample_entry(
            "脚本控制器",
            "<% const lore = getwi('main', 'status'); setvar('synced', true); %>",
        );
        assert_eq!(
            detect_entry_role_and_audience(&ejs_ctrl),
            (
                EntrySemanticRole::Executable,
                EntryAudience::Foreground,
                None
            )
        );

        let skill = sample_entry(
            "叙事美学与反八股文风引擎",
            "避免模板化比喻，优先动作与细节。",
        );
        assert_eq!(
            detect_entry_role_and_audience(&skill),
            (
                EntrySemanticRole::ProceduralSkill,
                EntryAudience::Foreground,
                None
            )
        );

        let reference = sample_entry("维多利亚贵族礼仪手册", "正式晚宴应遵循三段式致意礼仪。");
        assert_eq!(
            detect_entry_role_and_audience(&reference),
            (
                EntrySemanticRole::ReferenceKnowledge,
                EntryAudience::Foreground,
                None
            )
        );

        let character = sample_entry("拉菲", "<外貌>白色长发</外貌><性格>慵懒嗜睡</性格>");
        assert_eq!(
            detect_entry_role_and_audience(&character),
            (
                EntrySemanticRole::DeclarativeEntity,
                EntryAudience::Foreground,
                None
            )
        );

        // TavernDB-ACU- blob detection.
        let taverndb_blob = sample_entry("TavernDB-ACU-State", "{}");
        assert!(is_plugin_blob_entry(&taverndb_blob));
        assert_eq!(
            detect_entry_role_and_audience(&taverndb_blob),
            (
                EntrySemanticRole::Executable,
                EntryAudience::SystemOnly,
                None
            )
        );

        // Rich character lore embedding a base64 icon should NOT be misclassified as a blob.
        let rich_prose =
            "凯尔希是罗德岛医疗项目领头人，拥有极其渊博的泰拉历史与源石医学知识。".repeat(20);
        let mixed_b64 = sample_entry(
            "凯尔希",
            &format!(
                "{rich_prose}\n<!-- data:image/png;base64,{} -->",
                "B".repeat(1600)
            ),
        );
        assert!(!is_plugin_blob_entry(&mixed_b64));

        // Character card with light EJS interpolation inside rich prose stays DeclarativeEntity.
        let templated_char = sample_entry(
            "德克萨斯",
            "<% if (getvar('trust') > 10) { %>德克萨斯沉默寡言，却总是在关键时刻保护企鹅物流的同伴，她的双剑与剑雨技艺在龙门街头闻名遐迩，习惯叼着一根巧克力棒冷静观察周围局势。<% } %>",
        );
        assert_eq!(
            detect_entry_role_and_audience(&templated_char),
            (
                EntrySemanticRole::DeclarativeEntity,
                EntryAudience::Foreground,
                None
            )
        );

        // Character inside a reference-named book stays DeclarativeEntity if it has entity facets.
        let mut char_in_ref_book = sample_entry(
            "陈",
            "外貌：深蓝长发与龙角。\n性格：刚正不阿，恪守职责。\n服装：近卫局制式制服。",
        );
        char_in_ref_book.book_name = "明日方舟资料集".to_string();
        assert_eq!(
            detect_entry_role_and_audience(&char_in_ref_book),
            (
                EntrySemanticRole::DeclarativeEntity,
                EntryAudience::Foreground,
                None
            )
        );
    }

    #[test]
    fn strip_acu_meta_comment_removes_html_bare_truncated_and_dangling_markers() {
        assert_eq!(
            strip_acu_meta_comment(
                r#"沧溟-苍蓝舰装档案 <!-- ACU_SKILL_META_START {"entity":"沧溟","faction":"东煌"} ACU_SKILL_META_END -->"#
            ),
            "沧溟-苍蓝舰装档案"
        );
        assert_eq!(
            strip_acu_meta_comment(
                r#"前置 <!-- ACU_SKILL_META_START {"description":"x"} ACU_SKILL_META_END --> 后置"#
            ),
            "前置 后置"
        );
        assert_eq!(
            strip_acu_meta_comment(
                r#"五感引擎 ACU_SKILL_META_START {"description":"五感"} ACU_SKILL_META_END 补充"#
            ),
            "五感引擎 补充"
        );
        assert_eq!(
            strip_acu_meta_comment(
                r#"沧溟 <!-- ACU_SKILL_META_START {"entity":"沧溟","truncated":true"#
            ),
            "沧溟"
        );
        assert_eq!(
            strip_acu_meta_comment(r#"沧溟   ACU_SKILL_META_START {"truncated":1"#),
            "沧溟"
        );
        assert_eq!(
            strip_acu_meta_comment("  沧溟   <!--   -->  档案  <!-- "),
            "沧溟 档案"
        );
    }

    #[test]
    fn character_entry_with_acu_meta_comment_stays_declarative_entity() {
        let content = "<core_profile>\n舰船全称：沧溟\n舰船代号：苍蓝巡洋\n舷号：DD-09\n</core_profile>\n<outfits>\n深蓝礼装与披风。\n</outfits>\n<voice_lines>\n「潮声起时，舰炮已就位。」\n</voice_lines>";

        // 1. Metadata JSON without description/trigger_when (raw comment still contains literal "SKILL").
        let mut entity_tag_only = sample_entry(
            r#"沧溟-苍蓝舰装档案 <!-- ACU_SKILL_META_START {"entity":"沧溟","tags":["舰娘"]} ACU_SKILL_META_END -->"#,
            content,
        );
        entity_tag_only.book_name = "角色百科资料集".to_string();
        assert_eq!(
            detect_entry_role_and_audience(&entity_tag_only),
            (
                EntrySemanticRole::DeclarativeEntity,
                EntryAudience::Foreground,
                None
            )
        );

        // 2. Metadata JSON WITH description/trigger_when on a character sheet MUST still stay DeclarativeEntity.
        let entity_with_acu_desc = sample_entry(
            r#"沧溟-苍蓝舰装档案 <!-- ACU_SKILL_META_START {"entity":"沧溟","description":"沧溟角色核心设定","trigger_when":"提及沧溟或东煌舰队时"} ACU_SKILL_META_END -->"#,
            content,
        );
        assert!(parse_acu_skill_meta(&entity_with_acu_desc.comment).is_some());
        assert_eq!(
            detect_entry_role_and_audience(&entity_with_acu_desc),
            (
                EntrySemanticRole::DeclarativeEntity,
                EntryAudience::Foreground,
                None
            )
        );

        // 3. Genuine skill entry whose comment explicitly carries strong non-entity skill cues
        //    stays ProceduralSkill even if its body mentions character appearance/clothing.
        let sensory_skill = sample_entry(
            "视觉触觉描写引擎A",
            "描写角色外貌与服装材质时，应通过光线反射、布料褶皱与触感温度展开细节。",
        );
        assert_eq!(
            detect_entry_role_and_audience(&sensory_skill),
            (
                EntrySemanticRole::ProceduralSkill,
                EntryAudience::Foreground,
                None
            )
        );
    }

    #[test]
    fn real_world_nsfw_sensory_books_and_acu_story_entries_classify_accurately() {
        // 1. Generic NSFW / sensory-craft packs classify as ProceduralSkill (even if name includes `辞典`).
        let mut nsfw_entry =
            sample_entry("异种亲密感官描写", "注重触感、体温与呼吸节奏的细致刻画。");
        nsfw_entry.book_name = "人外nsfw".to_string();
        assert_eq!(
            detect_entry_role_and_audience(&nsfw_entry),
            (
                EntrySemanticRole::ProceduralSkill,
                EntryAudience::Foreground,
                None
            )
        );

        let mut adult_dict =
            sample_entry("感官细节词库", "提供亲密互动时的动作与五感细节描写参考。");
        adult_dict.book_name = "通用情色感官辞典v1.0".to_string();
        assert_eq!(
            detect_entry_role_and_audience(&adult_dict),
            (
                EntrySemanticRole::ProceduralSkill,
                EntryAudience::Foreground,
                None
            )
        );

        // 2. Story/lore entry with ACU description metadata but NO `trigger_when` and NO skill cues
        //    must stay DeclarativeEntity rather than being misclassified as ProceduralSkill.
        let mut bang_story = sample_entry(
            r#"MyGO剧情01·灯与爱音相遇 <!-- ACU_SKILL_META_START {"version":1,"description":"MyGO剧情01·灯与爱音相遇"} ACU_SKILL_META_END -->"#,
            "春末的羽丘女子学园走廊里，刚刚转学归来的千早爱音在天文部教室门前遇见了抱着笔记本的高松灯。",
        );
        bang_story.book_name = "BanG! Cross·世界书".to_string();
        assert_eq!(
            detect_entry_role_and_audience(&bang_story),
            (
                EntrySemanticRole::DeclarativeEntity,
                EntryAudience::Foreground,
                None
            )
        );

        // 3. Real Azur Lane / Arknights character sheet cues protect character cards as DeclarativeEntity.
        let azur_char = sample_entry(
            r#"拉菲 <!-- ACU_SKILL_META_START {"version":1,"description":"拉菲角色资料"} ACU_SKILL_META_END -->"#,
            "\u{FEFF}<character_information character=\"拉菲\">\n核心身份:\n  稀有度: 精锐\n台词:\n  主界面台词: 拉菲困了\n  摸头台词: 指挥官的手很温暖\n</character_information>",
        );
        assert_eq!(
            detect_entry_role_and_audience(&azur_char),
            (
                EntrySemanticRole::DeclarativeEntity,
                EntryAudience::Foreground,
                None
            )
        );
    }

    #[test]
    fn turn_contract_and_rpg_gameplay_cues_classify_as_skills_without_affecting_character_cards() {
        // 1. Real tavern turn-contract entries (even when their body references character appearance/personality/voice).
        for (book, comment, content) in [
            (
                "明日方舟v0.3",
                "[强调]:user锚定",
                "始终锚定博士身份与立场，角色外貌、性格与人际关系变化不可替用户做出决策。",
            ),
            (
                "明日方舟v0.3",
                "[强调]:Mon3tr锚定",
                "Mon3tr仅听从凯尔希与既定指令，禁止擅自改写其外貌、性格或语音风格。",
            ),
            (
                "明日方舟v0.3",
                "[强调]:防全知",
                "绝对禁止人物拥有上帝视角，未在场角色无法知晓密室中的对话内容。",
            ),
            (
                "明日方舟v0.3",
                "[强调]:备注",
                "每楼必须遵守时间线连续性与空间位置约束。",
            ),
            (
                "魔龙物语",
                "【魔龙·状态栏】",
                "每次行动结束后必须输出完整状态栏，同步当前服装、外貌状态与生命值。",
            ),
            (
                "魔龙物语",
                "A1_变量输出契约",
                "每次输出必须附带 JSON 变量块以记录好感度与背包变动。",
            ),
            (
                "魔龙物语",
                "A2_语言规范",
                "严格遵循中世纪奇幻语域，统一角色语音与口癖呈现，禁止现代网络用语。",
            ),
            (
                "都市物语",
                "回合行动选项",
                "每次回复必须在文末给出三个行动选项，严禁替玩家决定台词。",
            ),
        ] {
            let mut entry = sample_entry(comment, content);
            entry.book_name = book.to_string();
            assert_eq!(
                detect_entry_role_and_audience(&entry),
                (
                    EntrySemanticRole::ProceduralSkill,
                    EntryAudience::Foreground,
                    None
                ),
                "expected ProceduralSkill for turn-contract entry {book}/{comment}"
            );
        }

        // 2. RPG / gameplay mechanics entries classify as ProceduralSkill via generic cues & structure.
        for (book, comment, content) in [
            (
                "魔龙物语",
                "【魔龙·属性克制规则】",
                "火、水、风、土四大元素属性存在克制循环：\n- 若顺属性施法：伤害 +25%。\n- 若逆属性施法：消耗双倍魔力且必须进行反噬判定。",
            ),
            (
                "魔龙物语",
                "[设定]:能力分级标准",
                "能力自第1阶至第9阶逐级递增，跨两阶交战默认压制先手判定。",
            ),
            (
                "玄渊界",
                "世界观/灵能体系",
                "层级: 第1重 淬体 (Lv.1)\n层级: 第2重 引气 (Lv.2)\n每重对应独立上限，越级施展必须通过反噬检定。",
            ),
            (
                "魔龙物语",
                "战斗结算",
                "<combat_system>采用回合制交替行动，敏捷高者取得先手并按伤害公式结算。</combat_system>",
            ),
        ] {
            let mut entry = sample_entry(comment, content);
            entry.book_name = book.to_string();
            assert_eq!(
                detect_entry_role_and_audience(&entry),
                (
                    EntrySemanticRole::ProceduralSkill,
                    EntryAudience::Foreground,
                    None
                ),
                "expected ProceduralSkill for RPG/gameplay entry {book}/{comment}"
            );
        }

        // 3. Character profile entries remain DeclarativeEntity even when mentioning 技能 / 能力.
        for (comment, content) in [
            (
                "[角色]:阿米娅",
                "干员档案：阿米娅\n外貌：棕色长发与卡特斯兔耳。\n性格：温和坚韧。\n矿石病感染情况：体表有源石结晶分布。\n核心能力与技能：擅长奇美拉源石技艺与情绪共鸣，战斗技能可在危急时刻强化攻击。",
            ),
            (
                "[角色]:Mon3tr",
                "干员档案：Mon3tr\n外貌：暗绿色结晶骨骼与巨爪构筑的脊椎造物。\n性格：寡言冷峻，对凯尔希保持绝对忠诚。\n能力与技能：高机动近战撕裂技能与真实伤害爆发能力。",
            ),
            (
                "[角色]:凯尔希",
                "干员档案：凯尔希\n外貌：灰绿色短发，佩带罗德岛白大褂。\n性格：冷静克制，言语深沉。\n服装：制式医疗白大褂与黑色高领内搭。\n技能与能力：精通源石医学与战场指挥，可部署Mon3tr协同作战。",
            ),
        ] {
            let mut entry = sample_entry(comment, content);
            entry.book_name = "明日方舟v0.3".to_string();
            assert_eq!(
                detect_entry_role_and_audience(&entry),
                (
                    EntrySemanticRole::DeclarativeEntity,
                    EntryAudience::Foreground,
                    None
                ),
                "character card {comment} must remain DeclarativeEntity"
            );
        }
    }

    #[test]
    fn topic_nouns_and_explicit_profile_headers_do_not_override_entity_profiles() {
        let profile_body = "外貌：银发青瞳，身着素白剑袍。\n性格：外冷内热，行事果断。\n背景故事：自幼拜入宗门，历经数次境界突破。";

        // 1. Explicit entity profile headers & topic-noun titles on entity profiles stay DeclarativeEntity.
        for (comment, content) in [
            ("人物档案：某角色的能量体系与实力分级", profile_body),
            ("林清霜的能量体系与实力分级", profile_body),
            ("[角色]:某角色（含状态栏说明）", profile_body),
            (
                "Character Profile: Status Bar & Turn Contract Notes",
                profile_body,
            ),
        ] {
            let entry = sample_entry(comment, content);
            assert_eq!(
                detect_entry_role_and_audience(&entry),
                (
                    EntrySemanticRole::DeclarativeEntity,
                    EntryAudience::Foreground,
                    None
                ),
                "entity profile `{comment}` must stay DeclarativeEntity"
            );
        }

        // 2. Non-entity rulebook entries and explicit turn-contract directives stay ProceduralSkill.
        for (book, comment, content) in [
            (
                "魔龙物语",
                "【魔龙·属性判定规则】",
                "火、水、风、土四大元素属性存在克制循环，逆属性施法必须消耗双倍魔力。",
            ),
            (
                "魔龙物语",
                "[设定]:能力分级标准",
                "能力自第1阶至第9阶逐级递增，跨两阶交战默认压制先手判定。",
            ),
            (
                "玄渊界",
                "世界观/灵能体系",
                "层级: 第1重\n层级: 第2重\n每重需逐层突破并匹配对应上限。",
            ),
            (
                "明日方舟v0.3",
                "[强调]:user锚定",
                "始终锚定博士身份与立场，角色外貌、性格与人际关系变化不可替用户做出决策。",
            ),
            (
                "魔龙物语",
                "【魔龙·状态栏】",
                "每次行动结束后必须输出完整状态栏，同步当前服装、外貌状态与生命值。",
            ),
        ] {
            let mut entry = sample_entry(comment, content);
            entry.book_name = book.to_string();
            assert_eq!(
                detect_entry_role_and_audience(&entry),
                (
                    EntrySemanticRole::ProceduralSkill,
                    EntryAudience::Foreground,
                    None
                ),
                "rulebook/contract `{book}/{comment}` must stay ProceduralSkill"
            );
        }
    }

    #[test]
    fn split_compound_world_key_preserves_regex_and_splits_cjk_separators() {
        assert_eq!(split_compound_world_key(""), Vec::<&str>::new());
        assert_eq!(split_compound_world_key("   "), Vec::<&str>::new());
        assert_eq!(split_compound_world_key("，，、；"), Vec::<&str>::new());

        // Plain single keys remain intact (including ASCII comma phrases).
        assert_eq!(split_compound_world_key("阿米娅"), vec!["阿米娅"]);
        assert_eq!(
            split_compound_world_key("Alice, Queen of Hearts"),
            vec!["Alice, Queen of Hearts"]
        );

        // Regex literals remain completely untouched even if containing Chinese separators.
        assert_eq!(split_compound_world_key("/foo/i"), vec!["/foo/i"]);
        assert_eq!(
            split_compound_world_key(" /烈焰，寒冰|雷霆/gi "),
            vec!["/烈焰，寒冰|雷霆/gi"]
        );

        // Full-width/Chinese compound key separators split cleanly and drop empty segments.
        assert_eq!(split_compound_world_key("烈焰，寒冰"), vec!["烈焰", "寒冰"]);
        assert_eq!(
            split_compound_world_key(" 烈焰 ， 寒冰 、 雷霆 ； 暗影 ， "),
            vec!["烈焰", "寒冰", "雷霆", "暗影"]
        );
    }

    #[test]
    fn pure_structural_wrapper_entries_are_system_only_assets_while_tagged_prose_stays_foreground()
    {
        for wrapper in [
            "<nsfw>",
            "</nsfw>",
            "  <system>  ",
            "</lore>",
            "<nsfw>\n</nsfw>",
            "<!-- section start -->",
            "<!-- begin -->\n<nsfw>",
            "<hr />",
            "\u{FEFF}<世界观>",
        ] {
            assert!(
                is_pure_structural_wrapper_entry(wrapper),
                "expected structural wrapper for `{wrapper}`"
            );
            let mut entry = sample_entry("结构包裹", wrapper);
            entry.book_name = "人外nsfw".to_string();
            assert_eq!(
                detect_entry_role_and_audience(&entry),
                (
                    EntrySemanticRole::AssetComponent,
                    EntryAudience::SystemOnly,
                    None
                ),
                "wrapper `{wrapper}` must classify as AssetComponent/SystemOnly"
            );
        }

        let long_comment = format!("<!-- {} -->", "x".repeat(130));
        for non_wrapper in [
            "",
            "   \n\t ",
            "<nsfw>正文</nsfw>",
            "<div>hello</div>",
            "<nsfw",
            "<nsfw><unclosed",
            "<!-- unclosed",
            "plain text",
            "<a><b><c>",
            "<% setvar('hp', 100); %>",
            "<if sql=\"SELECT 1\">",
            "</nsfw/>",
            long_comment.as_str(),
        ] {
            assert!(
                !is_pure_structural_wrapper_entry(non_wrapper),
                "expected non-wrapper for `{non_wrapper}`"
            );
        }

        let tagged_prose = sample_entry("角色片段", "<tag>content</tag>");
        assert_eq!(
            detect_entry_role_and_audience(&tagged_prose),
            (
                EntrySemanticRole::DeclarativeEntity,
                EntryAudience::Foreground,
                None
            )
        );
    }

    #[test]
    fn skill_book_entries_mentioning_entity_words_stay_procedural_skill_unless_explicit_profile() {
        for (book, comment, content) in [
            (
                "通用感官描写引擎",
                "近景氛围特写模板",
                "围绕对象的外貌光影、服装材质、性格反应与人际关系张力展开细致描写。",
            ),
            (
                "成人情色NSFW描写包",
                "室内光影与触觉节奏",
                "通过服装褶皱、外貌神态与性格反应在静谧空间中层层递进氛围描写。",
            ),
        ] {
            let mut entry = sample_entry(comment, content);
            entry.book_name = book.to_string();
            assert_eq!(
                detect_entry_role_and_audience(&entry),
                (
                    EntrySemanticRole::ProceduralSkill,
                    EntryAudience::Foreground,
                    None
                ),
                "skill pack entry `{book}/{comment}` must stay ProceduralSkill"
            );
        }

        // Explicit entity profile headers remain DeclarativeEntity even inside a skill-named book.
        for (book, comment, content) in [
            (
                "通用感官描写引擎",
                "[角色]:阿米娅",
                "外貌：棕色长发与兔耳。\n性格：温和坚韧。\n服装：罗德岛黑色外套。",
            ),
            (
                "成人情色NSFW描写包",
                "沧溟-苍蓝舰装档案",
                "外貌：银蓝长发。\n性格：冷静沉稳。\n服装：深蓝礼装与披风。",
            ),
        ] {
            let mut entry = sample_entry(comment, content);
            entry.book_name = book.to_string();
            assert_eq!(
                detect_entry_role_and_audience(&entry),
                (
                    EntrySemanticRole::DeclarativeEntity,
                    EntryAudience::Foreground,
                    None
                ),
                "explicit entity profile `{book}/{comment}` must stay DeclarativeEntity"
            );
        }
    }

    #[test]
    fn compute_entry_compile_fingerprint_tracks_metadata_and_content_without_updated_at_change() {
        use crate::models::world_info::{SelectiveLogic, WorldEntryCharacterFilter};

        let mut base = sample_entry("银门", "位于神殿北侧的古老银门。");
        base.keys = vec!["银门".into()];
        base.secondary_keys = vec!["钥匙".into()];
        base.inclusion_group = "grp".into();
        base.updated_at_ms = 1_000;

        let fp_base = compute_entry_compile_fingerprint(&base);
        assert_eq!(fp_base.len(), 64);

        // Changing `updated_at_ms` alone does not change compilation input fingerprint.
        let mut only_timestamp = base.clone();
        only_timestamp.updated_at_ms = 9_999;
        assert_eq!(compute_entry_compile_fingerprint(&only_timestamp), fp_base);

        // Modifying `comment` changes fingerprint with identical `updated_at_ms` and `content`.
        let mut comment_changed = base.clone();
        comment_changed.comment = "银门·修改后".into();
        assert_ne!(compute_entry_compile_fingerprint(&comment_changed), fp_base);

        // Modifying `keys` changes fingerprint with identical `updated_at_ms` and `content`.
        let mut keys_changed = base.clone();
        keys_changed.keys = vec!["银门".into(), "北门".into()];
        assert_ne!(compute_entry_compile_fingerprint(&keys_changed), fp_base);

        // Clearing `inclusion_group` from `"grp"` to `""` changes fingerprint.
        let mut group_cleared = base.clone();
        group_cleared.inclusion_group.clear();
        assert_ne!(compute_entry_compile_fingerprint(&group_cleared), fp_base);

        // Modifying selective / selective_logic / constant / disabled / character_filter changes fingerprint.
        let mut selective_changed = base.clone();
        selective_changed.selective = false;
        assert_ne!(
            compute_entry_compile_fingerprint(&selective_changed),
            fp_base
        );

        let mut logic_changed = base.clone();
        logic_changed.selective_logic = SelectiveLogic::AndAll;
        assert_ne!(compute_entry_compile_fingerprint(&logic_changed), fp_base);

        let mut constant_changed = base.clone();
        constant_changed.constant = true;
        assert_ne!(
            compute_entry_compile_fingerprint(&constant_changed),
            fp_base
        );

        let mut disabled_changed = base.clone();
        disabled_changed.disabled = true;
        assert_ne!(
            compute_entry_compile_fingerprint(&disabled_changed),
            fp_base
        );

        let mut filter_changed = base.clone();
        filter_changed.character_filter = Some(WorldEntryCharacterFilter {
            is_exclude: false,
            names: vec!["阿米娅".into()],
            tags: vec!["罗德岛".into()],
        });
        assert_ne!(compute_entry_compile_fingerprint(&filter_changed), fp_base);

        // Updating `content` while keeping a stale `content_sha256` MUST still change fingerprint.
        let mut stale_sha = base.clone();
        stale_sha.content = "内容已被直接篡改，但缓存的 content_sha256 未刷新。".into();
        assert_eq!(stale_sha.content_sha256, base.content_sha256);
        assert_ne!(compute_entry_compile_fingerprint(&stale_sha), fp_base);

        // Length-prefixed framing prevents boundary collisions across adjacent fields / slice elements.
        let mut split_a = base.clone();
        split_a.keys = vec!["ab".into(), "c".into()];
        let mut split_b = base.clone();
        split_b.keys = vec!["a".into(), "bc".into()];
        assert_ne!(
            compute_entry_compile_fingerprint(&split_a),
            compute_entry_compile_fingerprint(&split_b)
        );
    }

    #[test]
    fn has_dynamic_ejs_logic_distinguishes_comments_whitespace_and_executable_tags() {
        assert!(!has_dynamic_ejs_logic("普通世界观设定文本，无模板标签。"));
        assert!(!has_dynamic_ejs_logic(
            "<%# 纯注释：if (getvar('x')) { %>静态正文"
        ));
        assert!(!has_dynamic_ejs_logic("<%   \n\t  %>静态正文"));
        assert!(!has_dynamic_ejs_logic("未闭合的 <% if (x) 文本"));

        assert!(has_dynamic_ejs_logic(
            "当前好感：<%= getvar('affection') %>"
        ));
        assert!(has_dynamic_ejs_logic("名称：<%- name -%>"));
        assert!(has_dynamic_ejs_logic(
            "<% if (getvar('door_open')) { %>开<% } else { %>关<% } %>"
        ));
        assert!(has_dynamic_ejs_logic("<% setvar('visited', true); %>"));
        assert!(has_dynamic_ejs_logic("<%# 注释 %><%= trust %>"));
    }

    #[test]
    fn mixed_rulebook_entity_profiles_stay_declarative_entity() {
        // Explicit body profile header inside a rulebook-named book stays DeclarativeEntity.
        let mut amiya_in_rulebook = sample_entry(
            "阿米娅",
            "人物档案：阿米娅是罗德岛公开领袖，外貌为棕发兔耳，性格温和坚定地同行。",
        );
        amiya_in_rulebook.book_name = "错槽规则书".to_string();
        assert_eq!(
            detect_entry_role_and_audience(&amiya_in_rulebook),
            (
                EntrySemanticRole::DeclarativeEntity,
                EntryAudience::Foreground,
                None
            )
        );

        // Profile-like character sheet without explicit header or skill cues in a rulebook stays DeclarativeEntity.
        let mut plain_profile_in_rulebook = sample_entry(
            "拉菲",
            "外貌：银白色长发与兔耳发饰。\n性格：慵懒嗜睡但战斗冷静。\n服装：红白水手服与披风。",
        );
        plain_profile_in_rulebook.book_name = "混合规则书".to_string();
        assert_eq!(
            detect_entry_role_and_audience(&plain_profile_in_rulebook),
            (
                EntrySemanticRole::DeclarativeEntity,
                EntryAudience::Foreground,
                None
            )
        );

        // Entry with a strong skill title in a rulebook remains ProceduralSkill even if body mentions profile cues.
        let mut strong_skill_in_rulebook = sample_entry(
            "感官描写规范",
            "人物档案：示范模板。描写外貌、性格与服装时需结合五感细节。",
        );
        strong_skill_in_rulebook.book_name = "错槽规则书".to_string();
        assert_eq!(
            detect_entry_role_and_audience(&strong_skill_in_rulebook),
            (
                EntrySemanticRole::ProceduralSkill,
                EntryAudience::Foreground,
                None
            )
        );
    }

    #[test]
    fn generic_everyday_term_distinguishes_common_words_from_domain_terms() {
        // Empty, whitespace, and single-char terms.
        for trivial in ["", "   ", "鞋", "a", "A"] {
            assert!(
                is_generic_everyday_term(trivial),
                "expected trivial term `{trivial}` to be generic"
            );
        }

        // High-frequency everyday Chinese & English words (including case/whitespace normalization).
        for everyday in [
            "冷雨", "脱下", "穿好", "鞋子", "皮鞋", "袜子", "光脚", "手套", "围巾", "外套", "衣服",
            "裙子", "裤子", "头发", "手指", "皮肤", "呼吸", "眼神", "脚步", "声音", "光线", "空气",
            "味道", "温度", "天气", "下雨", "窗外", "会议", "机械", "shoes", "  Shoes ", "socks",
            "clothes", "gloves", "hair", "hand", "eyes", "voice", "breath",
        ] {
            assert!(
                is_generic_everyday_term(everyday),
                "expected everyday term `{everyday}` to be generic"
            );
        }

        // 3-char CJK words composed of a single-char modifier prefix + 2-char everyday word.
        for modified in ["旧皮鞋", "新外套", "湿鞋子", "黑手套", "破袜子", "脏衣服"]
        {
            assert!(
                is_generic_everyday_term(modified),
                "expected modified everyday term `{modified}` to be generic"
            );
        }

        // Compound domain terms & specific non-everyday concepts must strictly return false.
        for specific in [
            "半指手套",
            "触手",
            "鞋交",
            "克苏鲁",
            "深潜者",
            "密斯卡托尼克",
            "eldritch",
            "阿米娅",
            "罗德岛",
        ] {
            assert!(
                !is_generic_everyday_term(specific),
                "expected specific domain term `{specific}` to NOT be generic"
            );
        }
    }

    #[test]
    fn explicit_declarative_lore_prefix_helper_handles_brackets_colons_and_non_lore_tags() {
        for matched in [
            "[设定]:泰拉个体武器",
            "[设定]：泰拉个体武器",
            "[设定] 泰拉个体武器",
            "［设定］：泰拉个体武器",
            "【世界观】：泰拉地理",
            "【设定：泰拉个体武器】",
            "[角色]:阿米娅",
            "[人物]:博士",
            "[干员]:凯尔希",
            "[组织]:罗德岛",
            "[势力]:企鹅物流",
            "[阵营]:乌萨斯",
            "[地点]:龙门",
            "[地区]:卡西米尔",
            "[城市]:切尔诺伯格",
            "[历史]:泰拉历法",
            "[物品]:源石锭",
            "[武器]:制式弩",
            "[装备]:战术护甲",
            "[载具]:移动城市",
            "[种族]:萨科塔",
            "[生物]:源石虫",
            "[lore]: terra weapons",
            "[world]：terra",
            "[character]: amiya",
            "[faction]: rhodes island",
            "[location]: lungmen",
            "[item]: originium",
            "设定:泰拉个体武器",
            "世界观：泰拉地理",
            "lore: terra weapons",
            "01_[设定]:泰拉个体武器",
        ] {
            assert!(
                has_explicit_declarative_lore_prefix(matched),
                "expected declarative lore prefix for `{matched}`"
            );
        }

        for non_matched in [
            "",
            "   ",
            "[强调]:防全知",
            "[mvu_update] 状态更新",
            "【魔龙·状态栏】",
            "[规则]:战斗规则",
            "[设定集]:泰拉",
            "设定集：泰拉",
            "泰拉个体武器",
            "世界观文风规范",
        ] {
            assert!(
                !has_explicit_declarative_lore_prefix(non_matched),
                "expected non-declarative prefix for `{non_matched}`"
            );
        }
    }

    #[test]
    fn explicit_declarative_lore_entries_stay_declarative_without_breaking_mechanics_tables() {
        // 1. Declarative lore entry whose intro casually says "请参考以下条目来描写..."
        //    and whose body mentions occasional in-universe constraints/mechanisms must remain
        //    DeclarativeEntity (never misclassified as ProceduralSkill / skill:prose_style).
        let weapon_lore = "本条目总结了在明日方舟世界观下个体使用的常见武器种类，请参考以下条目来描写明日方舟世界观下不同个体所持有的武器。\n\
            一、冷兵器：刀剑枪戟与重装盾牌在泰拉各国广泛使用，常以源石工艺强化。\n\
            二、弓弩：受制于铳械造价与管制，各国常规部队多配备复合弓与机械弩，激发机制稳定。\n\
            三、铳械：拉特兰特有远程武器，使用前必须具备源石技艺适应性，拉特兰法律禁止非萨科塔私自仿制。\n\
            四、施术单元：术师借助法杖、短杖或便携法阵稳定施展源石技艺，其核心类似微型源石引擎。\n\
            五、日常佩戴：雇佣兵与信使往往兼备近战匕首与便携弩具，文风上按人物出身自然呈现即可。";

        for (comment, constant) in [
            ("[设定]:泰拉个体武器", false),
            ("[设定]:泰拉个体武器", true),
            ("【设定】：泰拉个体武器", false),
            ("［武器］：泰拉个体武器", true),
            ("[lore]: terra individual weapons", true),
        ] {
            let mut entry = sample_entry(comment, weapon_lore);
            entry.book_name = "明日方舟v0.3".to_string();
            entry.constant = constant;
            assert_eq!(
                detect_entry_role_and_audience(&entry),
                (
                    EntrySemanticRole::DeclarativeEntity,
                    EntryAudience::Foreground,
                    None
                ),
                "declarative lore `{comment}` (constant={constant}) must remain DeclarativeEntity"
            );
        }

        // Qualified title cue (`系统`) on pure descriptive lore must not misfire on `"描写"` alone.
        let mut orbital_lore = sample_entry(
            "[设定]:轨道防御系统",
            "本条目介绍帝国环绕行星部署的防御阵列，请参考以下条目来描写其外观与部署位置。",
        );
        orbital_lore.constant = true;
        assert_eq!(
            detect_entry_role_and_audience(&orbital_lore),
            (
                EntrySemanticRole::DeclarativeEntity,
                EntryAudience::Foreground,
                None
            )
        );

        // 2. Power tier / mechanics tables with `[设定]:` prefix MUST remain ProceduralSkill.
        let power_tier_table = "层级：0 凡人：普通平民与未受训练者。\n\
            层级：1 精锐干员：具备专业战术素养或源石技艺的常规战力。\n\
            层级：2 高阶强者：可独自影响局部战局的顶尖作战单位。";

        for (comment, content) in [
            ("[设定]:战力分级标准", power_tier_table),
            ("[设定]:战力标准", power_tier_table),
            (
                "[设定]:战斗系统规则",
                "双方按敏捷先后行动，若闪避失败则承受全额伤害。",
            ),
            (
                "[设定]:魔法系统",
                "每次施法消耗魔力；若魔力归零则强制触发枯竭判定。",
            ),
            (
                "[设定]:补充约束",
                "1. 每楼必须保持时间线与空间位置连续。\n2. 严禁替用户做出行动或对话决策。\n3. 不得在未铺垫情况下泄露幕后秘密。\n4. 务必在文末保留当前位置线索。",
            ),
        ] {
            let mut entry = sample_entry(comment, content);
            entry.book_name = "明日方舟v0.3".to_string();
            assert_eq!(
                detect_entry_role_and_audience(&entry),
                (
                    EntrySemanticRole::ProceduralSkill,
                    EntryAudience::Foreground,
                    None
                ),
                "mechanics/rule entry `{comment}` must stay ProceduralSkill"
            );
        }
    }

    #[test]
    fn compile_fingerprint_is_header_isomorphic_between_stub_and_full_entry() {
        use crate::models::world_info::distill::refresh_entry_derived_fields;

        let mut full = sample_entry(
            "银门守则 @@policy:mandatory",
            "每次回复必须以【银门】开头。",
        );
        full.keys = vec!["银门".into(), "守则".into()];
        full.secondary_keys = vec!["神殿".into()];
        full.decorators = vec!["@@activate".into(), "@@policy:mandatory".into()];
        full.constant = true;
        full.inclusion_group = "grp_a".into();
        full.extra_raw_json = r#"{"uid":1,"comment":"银门守则"}"#.to_string();
        refresh_entry_derived_fields(&mut full, false);

        // Simulate `WorldEntryHeader::to_matcher_stub()`: empty `content`/`extra_raw_json`/L0/L1,
        // preserving `content_sha256` and all header fields.
        let mut stub = full.clone();
        stub.id = None;
        stub.content.clear();
        stub.l0_line.clear();
        stub.l1_card.clear();
        stub.l1_content_sha256.clear();
        stub.keys_text.clear();
        stub.extra_raw_json.clear();

        assert_eq!(
            compute_entry_compile_fingerprint(&stub),
            compute_entry_compile_fingerprint(&full),
            "header stub with persisted content_sha256 must match full entry fingerprint byte-for-byte"
        );

        // Adding `world_compiler_policy` inside `extra_raw_json` changes the fingerprint only when present.
        let mut with_extra_policy = full.clone();
        with_extra_policy.extra_raw_json =
            r#"{"uid":1,"world_compiler_policy":"mechanics"}"#.to_string();
        assert_ne!(
            compute_entry_compile_fingerprint(&with_extra_policy),
            compute_entry_compile_fingerprint(&full)
        );
    }

    #[test]
    fn parse_explicit_execution_policy_supports_decorators_comment_and_extra_raw_json() {
        // 1. Decorator takes highest precedence (case-insensitive + aliases).
        let mut dec_entry = sample_entry("普通条目标题 @@policy:background", "正文");
        dec_entry.decorators = vec!["@@POLICY:Mandatory".into()];
        dec_entry.extra_raw_json = r#"{"world_compiler_policy":"asset"}"#.to_string();
        assert_eq!(
            parse_explicit_execution_policy(&dec_entry),
            Some(EntryExecutionPolicy::MandatoryConstraint)
        );

        // 2. Comment directive fallback.
        for (comment, expected) in [
            (
                "旁白规则 @@policy:mandatory",
                EntryExecutionPolicy::MandatoryConstraint,
            ),
            (
                "背景设定 @@POLICY:Background_Lore",
                EntryExecutionPolicy::BackgroundLore,
            ),
            (
                "文风示范 [@@policy:style]",
                EntryExecutionPolicy::StyleExample,
            ),
            (
                "检定表 @@policy:mechanics",
                EntryExecutionPolicy::MechanicsRule,
            ),
            (
                "备用素材 @@policy:asset",
                EntryExecutionPolicy::AssetLibrary,
            ),
            ("动态规则 @@policy:state", EntryExecutionPolicy::StateRule),
            ("直触条目 @@policy:direct", EntryExecutionPolicy::DirectLore),
        ] {
            let entry = sample_entry(comment, "正文内容");
            assert_eq!(
                parse_explicit_execution_policy(&entry),
                Some(expected),
                "comment `{comment}` should parse to {expected:?}"
            );
        }

        // 3. `extra_raw_json` snake_case & camelCase & nested `extensions`.
        let mut raw_snake = sample_entry("标题", "正文");
        raw_snake.extra_raw_json =
            r#"{"world_compiler_policy":"mandatory_constraint"}"#.to_string();
        assert_eq!(
            parse_explicit_execution_policy(&raw_snake),
            Some(EntryExecutionPolicy::MandatoryConstraint)
        );

        let mut raw_camel = sample_entry("标题", "正文");
        raw_camel.extra_raw_json = r#"{"worldCompilerPolicy":"style"}"#.to_string();
        assert_eq!(
            parse_explicit_execution_policy(&raw_camel),
            Some(EntryExecutionPolicy::StyleExample)
        );

        let mut raw_ext = sample_entry("标题", "正文");
        raw_ext.extra_raw_json =
            r#"{"extensions":{"worldCompilerPolicy":"mechanics"}}"#.to_string();
        assert_eq!(
            parse_explicit_execution_policy(&raw_ext),
            Some(EntryExecutionPolicy::MechanicsRule)
        );

        // 4. Unknown or absent policy yields None.
        let mut none_entry = sample_entry("普通条目 @@policy:invalid", "正文");
        none_entry.extra_raw_json = r#"{"world_compiler_policy":"not_a_policy"}"#.to_string();
        assert_eq!(parse_explicit_execution_policy(&none_entry), None);
    }

    #[test]
    fn compact_behavioral_turn_constraint_detects_titleless_rules_without_false_positives() {
        let make_blue = |book: &str, comment: &str, content: &str| {
            let mut e = sample_entry(comment, content);
            e.book_name = book.to_string();
            e.constant = true;
            e
        };

        // Positive cases: title-independent functional blue-light turn constraints.
        for (book, comment, content) in [
            (
                "通用旅行书",
                "旁白规则",
                "每次回复必须以【旅行日志】开头，并使用第二人称。",
            ),
            (
                "通用旅行书",
                "",
                "每轮回答结尾必须附带三项行动建议，严禁替玩家决定台词。",
            ),
            (
                "Adventure Pack",
                "Narrative Patch",
                "Always write responses in second person and never speak for the user.",
            ),
            (
                "通用旅行书",
                "基础约束",
                "1. 必须保持时间线与空间位置前后连续。\n2. 严禁未铺垫直接跨场景瞬移。",
            ),
        ] {
            let entry = make_blue(book, comment, content);
            assert!(
                is_compact_behavioral_turn_constraint(&entry),
                "expected compact behavioral turn constraint for `{book}/{comment}`"
            );
            assert_eq!(
                detect_entry_role_and_audience(&entry),
                (
                    EntrySemanticRole::ProceduralSkill,
                    EntryAudience::Foreground,
                    None
                )
            );
        }

        // Non-constant entry must NOT qualify.
        let mut green_only = make_blue(
            "通用旅行书",
            "旁白规则",
            "每次回复必须以【旅行日志】开头，并使用第二人称。",
        );
        green_only.constant = false;
        assert!(!is_compact_behavioral_turn_constraint(&green_only));

        // Negative cases: ordinary blue-light facts, historical lore, declarative prefixes,
        // sensory/NSFW packs, entity profiles, and RPG numeric tables MUST return false.
        for (book, comment, content) in [
            ("古老神殿", "银门", "银门开启的唯一口令是紫藤花。"),
            (
                "泰拉通史",
                "卡兹戴尔历史",
                "卡兹戴尔历史：千年以前萨卡兹先民在荒原建立高塔，世代传承血脉与古老律法。",
            ),
            (
                "明日方舟v0.3",
                "[设定]:泰拉个体武器",
                "每次回复请参考本条目，拉特兰法律禁止非萨科塔私自仿制铳械。",
            ),
            (
                "通用感官描写引擎",
                "感官总纲",
                "每次回复必须细致描写材质与气味，强化五感层次。",
            ),
            (
                "人外nsfw",
                "亲密描写总纲",
                "每次输出必须细致描写材质、体温与气味变化。",
            ),
            (
                "日常世界书",
                "环境描写要求",
                "每次回复必须细致描写材质与气味。",
            ),
            (
                "剑湾规则书",
                "战斗检定表",
                "每次攻击必须掷 1d20 检定目标 AC 15，若命中则造成 +2 点伤害。",
            ),
            (
                "冒险世界",
                "艾拉拉",
                "姓名：艾拉拉\n种族：高等精灵\n阵营：银月议会\n武器：星辉长弓\n台词必须保持优雅。",
            ),
            (
                "叙事宪章",
                "反八股文风",
                "1. 必须避免模板化比喻。\n2. 严禁堆砌华丽辞藻。",
            ),
            (
                "全局异界机制书",
                "文风规范：古韵叙事法16",
                "【文风规范·古韵叙事法16】所有对白与旁白必须使用半文言古风句式与骈散结合韵律。",
            ),
            (
                "日常世界书",
                "文风规范：古韵叙事法16",
                "【文风规范·古韵叙事法16】所有对白与旁白必须使用半文言古风句式与骈散结合韵律。",
            ),
        ] {
            let entry = make_blue(book, comment, content);
            assert!(
                !is_compact_behavioral_turn_constraint(&entry),
                "negative case `{book}/{comment}` must NOT be misclassified as turn constraint"
            );
        }

        // Prose-style guide stays ProceduralSkill so local_compiler routes it to `prose_style`.
        let prose_guide = make_blue(
            "全局异界机制书",
            "文风规范：古韵叙事法16",
            "【文风规范·古韵叙事法16】所有对白与旁白必须使用半文言古风句式与骈散结合韵律。",
        );
        assert_eq!(
            detect_entry_role_and_audience(&prose_guide),
            (
                EntrySemanticRole::ProceduralSkill,
                EntryAudience::Foreground,
                None
            )
        );
    }

    #[test]
    fn structured_kv_entity_profiles_classify_without_fandom_hardcoding() {
        let generic_rpg = sample_entry(
            "艾拉拉",
            "姓名：艾拉拉\n种族：高等精灵\n阵营：银月议会\n武器：星辉长弓\n擅长远距离狙击与星象占卜。",
        );
        assert_eq!(
            detect_entry_role_and_audience(&generic_rpg),
            (
                EntrySemanticRole::DeclarativeEntity,
                EntryAudience::Foreground,
                None
            )
        );

        let inline_arknights = sample_entry(
            "年",
            "# 核心记录：年\n【代号】年｜【阵营归属】炎国·岁家｜【职业定位】重装\n【核心身份与外貌标签】红衣锻造师，龙角红瞳。",
        );
        assert_eq!(
            detect_entry_role_and_audience(&inline_arknights),
            (
                EntrySemanticRole::DeclarativeEntity,
                EntryAudience::Foreground,
                None
            )
        );
    }

    #[test]
    fn reference_encyclopedia_with_occasional_imperatives_stays_reference_knowledge() {
        let mut weapon_sections = Vec::with_capacity(15);
        weapon_sections.push(
            "### 滴血银匕\n寻常的银制仪祭短刃，日常保管时仅呈现微凉金属光泽，不附带额外效果。"
                .to_string(),
        );
        for idx in 1..=13 {
            let note = match idx {
                3 => "工坊规定：验收重甲前必须完成内衬徽记冲压，禁止未检验成品流入市集。",
                7 => "军械库条例指出，前线换柄修复时必须核对梣木握杆规格，严禁混用劣质软木。",
                11 => "学院图谱提醒学徒退火时务必留意稻草黄至深蓝紫的色温变化，切勿过度加热。",
                _ => "旧港工坊按年代记录各地锻造炉温、钢坯折叠工艺与兵刃形制演变。",
            };
            weapon_sections.push(format!("### 锻造纪年 {idx:02}\n{note}"));
        }
        weapon_sections.push(
            "### 赤色长剑\n以陨铁与绯红秘银合铸的双手仪祭长剑，剑鞘以黑檀木与黄铜包边制成。"
                .to_string(),
        );

        let mut weapon_encyclopedia = sample_entry("武器大百科", &weapon_sections.join("\n\n"));
        weapon_encyclopedia.book_name = "秘仪档案".to_string();
        assert_eq!(
            detect_entry_role_and_audience(&weapon_encyclopedia),
            (
                EntrySemanticRole::ReferenceKnowledge,
                EntryAudience::Foreground,
                None
            )
        );

        let ritual_encyclopedia_body = [
            "### 月蚀仪式\n古老银月教团失传的共鸣术式。档案官警示：在无防护圣坛之外引动该术式时必须在三息内稳住心神，切不可轻率对待。",
            "### 净水祈祷\n港务修道院日常使用的洁净祷文，用于沉淀饮水中的泥沙并祛除咸涩气味。",
            "### 唤风咒仪\n沿海气象行会的顺风导航祝法。行会章程规定只得在开阔海面施放，严禁在狭窄城区屋檐间滥用。",
            "### 星象历注\n历法司每年秋季修订一次潮汐与月相对照表，供远洋商船与灯塔守望员查验。",
        ]
        .join("\n\n");
        let mut ritual_encyclopedia = sample_entry("仪式百科", &ritual_encyclopedia_body);
        ritual_encyclopedia.book_name = "秘仪档案".to_string();
        assert_eq!(
            detect_entry_role_and_audience(&ritual_encyclopedia),
            (
                EntrySemanticRole::ReferenceKnowledge,
                EntryAudience::Foreground,
                None
            )
        );

        // True skill titles combining a skill cue + reference cue (e.g. `文风规范百科`) MUST stay ProceduralSkill.
        let mut style_encyclopedia = sample_entry(
            "文风规范百科",
            "所有对话与旁白均采用冷峻克制的古典叙事笔法。",
        );
        style_encyclopedia.book_name = "秘仪档案".to_string();
        assert_eq!(
            detect_entry_role_and_audience(&style_encyclopedia),
            (
                EntrySemanticRole::ProceduralSkill,
                EntryAudience::Foreground,
                None
            )
        );
    }
}
