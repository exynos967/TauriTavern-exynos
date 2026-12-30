//! Key ambiguity detection, ACU skill metadata parsing, guarded SQL predicate checks,
//! and semantic role/audience classification for WorldInfo entries.

use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::ir::{EntryAudience, EntrySemanticRole};
use crate::models::world_info::WorldEntry;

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

const GENERIC_EN_WORDS: &[&str] = &[
    "all",
    "an",
    "and",
    "as",
    "at",
    "back",
    "battle",
    "be",
    "big",
    "black",
    "blood",
    "blue",
    "body",
    "boy",
    "by",
    "character",
    "city",
    "dark",
    "day",
    "death",
    "do",
    "door",
    "earth",
    "enemy",
    "eye",
    "eyes",
    "face",
    "fight",
    "fire",
    "for",
    "friend",
    "from",
    "girl",
    "go",
    "god",
    "good",
    "hand",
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
    "king",
    "life",
    "light",
    "long",
    "look",
    "lord",
    "love",
    "magic",
    "man",
    "master",
    "me",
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
    "part",
    "people",
    "person",
    "place",
    "player",
    "power",
    "queen",
    "red",
    "room",
    "rule",
    "rules",
    "scene",
    "shadow",
    "skill",
    "small",
    "so",
    "status",
    "story",
    "system",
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
    "what",
    "when",
    "where",
    "which",
    "white",
    "will",
    "wind",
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
    "世界",
    "东西",
    "人物",
    "今天",
    "但是",
    "关系",
    "开始",
    "可以",
    "因为",
    "国家",
    "地方",
    "城市",
    "大家",
    "大人",
    "大陆",
    "头发",
    "女人",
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
    "今天",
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
    "衣服",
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

const SKILL_COMMENT_CUES: &[&str] = &[
    "文风",
    "笔法",
    "描写",
    "引擎",
    "叙事美学",
    "叙事规范",
    "反八股",
    "规则",
    "规则书",
    "铁律",
    "玩法",
    "判定",
    "检定",
    "机制",
    "心理模型",
    "写作指导",
    "写作规范",
    "感官",
    "叙事",
    "防抢话",
    "输出规范",
    "格式要求",
    "[强调]",
    "锚定",
    "防全知",
    "状态栏",
    "变量输出契约",
    "输出契约",
    "语言规范",
    "语言输出规范",
    "事件演出手册",
    "演出手册",
    "消费协议",
    "行动选项",
    "turn contract",
    "status bar",
    "output contract",
    "学说",
    "修炼体系",
    "战力分级",
    "回合制",
    "掉落结算",
    "业务契约",
    "专属名词替换",
    "style",
    "prose",
    "mechanics",
    "gameplay",
    "sensory",
    "writing rule",
    "narrative",
    "anti-cliche",
    "directive",
    "protocol",
    "pacing",
    "combat system",
    "skill",
    "nsfw",
    "色色",
    "做爱",
    "性癖",
    "调教",
    "足部",
    "鞋袜",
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
    "变量输出契约",
    "输出契约",
    "语言规范",
    "语言输出规范",
    "事件演出手册",
    "演出手册",
    "消费协议",
    "行动选项",
    "turn contract",
    "status bar",
    "output contract",
    "心理模型",
    "玩法",
    "玩法规则",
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
    "引擎",
    "叙事美学",
    "反八股",
    "写作",
    "感官",
    "玩法",
    "判定",
    "机制",
    "心理模型",
    "prose",
    "style",
    "mechanics",
    "sensory",
    "skills",
    "nsfw",
    "色色",
    "做爱",
    "性癖",
    "调教",
    "足部",
    "鞋袜",
    "女袜",
    "小玩具",
    "各类触手",
    "手套世界书",
];

const SKILL_CONTENT_CUES: &[&str] = &[
    "文风",
    "笔法",
    "描写",
    "引擎",
    "叙事美学",
    "反八股",
    "规则",
    "玩法",
    "判定",
    "机制",
    "心理模型",
    "严禁",
    "必须遵循",
    "禁止使用",
    "输出格式",
    "五感",
    "每楼必须",
    "每次行动结束后",
    "每次输出",
    "绝对禁止人物拥有上帝视角",
    "<combat_system>",
    "回合制",
    "先手",
    "prose style",
    "writing style",
    "mechanics",
    "do not write",
    "always describe",
    "sensory",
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
    "人物档案",
    "人物核心档案",
    "角色档案",
    "角色设定",
    "干员档案",
    "干员核心档案",
    "舰装档案",
    "character profile",
    "character_information",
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
    "干员档案",
    "干员核心档案",
    "舰装档案",
    "舰船全称",
    "舰船代号",
    "舷号",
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

    // 4. Entries guarded by external SQL / TavernDB predicates.
    if let Some(reason) = detect_guarded_external_predicate(&entry.content) {
        return (
            EntrySemanticRole::Executable,
            EntryAudience::Foreground,
            Some(reason),
        );
    }

    // 5. Outlet entries (`position == 7`) or pure EJS controller scripts.
    if entry.position == OUTLET_POSITION || is_pure_ejs_controller(&entry.content) {
        return (
            EntrySemanticRole::Executable,
            EntryAudience::Foreground,
            None,
        );
    }

    // 6. Procedural skills: ACU skill metadata with explicit `trigger_when` (for non-entity entries)
    // or style/sensory/mechanics directives.
    let cleaned_comment_lower = strip_acu_meta_comment(&entry.comment).to_lowercase();
    let content_lower = entry.content.to_lowercase();
    let book_lower = entry.book_name.to_lowercase();
    let is_entity_profile = if contains_any_cue(&book_lower, SKILL_BOOK_CUES) {
        has_explicit_entity_profile_header(&cleaned_comment_lower, &content_lower)
    } else {
        looks_like_entity_profile(&cleaned_comment_lower, &content_lower)
    };
    let has_acu_skill_trigger =
        parse_acu_skill_meta(&entry.comment).is_some_and(|meta| !meta.trigger_when.is_empty());

    if (has_acu_skill_trigger && !is_entity_profile)
        || is_procedural_skill_entry(&book_lower, &cleaned_comment_lower, &content_lower)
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
    let stripped = trimmed
        .trim_start_matches('^')
        .trim_end_matches('$')
        .trim();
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

fn has_explicit_entity_profile_header(
    cleaned_comment_lower: &str,
    content_lower: &str,
) -> bool {
    contains_any_cue(cleaned_comment_lower, EXPLICIT_ENTITY_PROFILE_HEADER_CUES)
        || content_lower
            .trim_start_matches(|ch: char| ch.is_whitespace() || ch == '\u{FEFF}')
            .starts_with("<character_information")
}

fn looks_like_entity_profile(cleaned_comment_lower: &str, content_lower: &str) -> bool {
    if has_explicit_entity_profile_header(cleaned_comment_lower, content_lower)
        || contains_any_cue(cleaned_comment_lower, ENTITY_PROFILE_CUES)
    {
        return true;
    }
    let mut hits = count_matching_cues(content_lower, ENTITY_PROFILE_CUES);
    // Avoid double-counting `"outfit"` and `"outfits"` as two distinct cues from the same word.
    if content_lower.contains("outfits") {
        hits = hits.saturating_sub(1);
    }
    hits >= 2
}

fn is_procedural_skill_entry(
    book_lower: &str,
    cleaned_comment_lower: &str,
    content_lower: &str,
) -> bool {
    if contains_any_cue(book_lower, SKILL_BOOK_CUES) {
        return !has_explicit_entity_profile_header(cleaned_comment_lower, content_lower);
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

    count_matching_cues(content_lower, SKILL_CONTENT_CUES) >= 2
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
    cues.iter().filter(|&&cue| haystack_lower.contains(cue)).count()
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
            detect_guarded_external_predicate(r#"<if sql="SELECT hp FROM party WHERE hp > 0">ok</if>"#)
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
            detect_guarded_external_predicate(
                r#"<IF cond = 'sql:SELECT 1 FROM flags'>分支</IF>"#
            ),
            Some("guarded_sql_if_predicate".to_string())
        );
        assert!(
            detect_guarded_external_predicate("<sql>SELECT * FROM inventory</sql>").is_some()
        );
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
            (EntrySemanticRole::Executable, EntryAudience::SystemOnly, None)
        );

        let initvar = sample_entry("[initvar] 默认变量", "{}");
        assert_eq!(
            detect_entry_role_and_audience(&initvar),
            (EntrySemanticRole::Executable, EntryAudience::SystemOnly, None)
        );

        let acu_blob = sample_entry("__ACU_TEMPLATE_DATA__", r#"{"version":1}"#);
        assert!(is_plugin_blob_entry(&acu_blob));
        assert_eq!(
            detect_entry_role_and_audience(&acu_blob),
            (EntrySemanticRole::Executable, EntryAudience::SystemOnly, None)
        );

        let b64_payload = "A".repeat(1800);
        let b64_entry = sample_entry("内嵌图标", &format!("data:image/png;base64,{b64_payload}"));
        assert!(is_plugin_blob_entry(&b64_entry));
        assert_eq!(
            detect_entry_role_and_audience(&b64_entry),
            (EntrySemanticRole::Executable, EntryAudience::SystemOnly, None)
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
            (EntrySemanticRole::Executable, EntryAudience::Foreground, None)
        );

        let ejs_ctrl = sample_entry(
            "脚本控制器",
            "<% const lore = getwi('main', 'status'); setvar('synced', true); %>",
        );
        assert_eq!(
            detect_entry_role_and_audience(&ejs_ctrl),
            (EntrySemanticRole::Executable, EntryAudience::Foreground, None)
        );

        let skill = sample_entry("叙事美学与反八股文风引擎", "避免模板化比喻，优先动作与细节。");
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
            (EntrySemanticRole::Executable, EntryAudience::SystemOnly, None)
        );

        // Rich character lore embedding a base64 icon should NOT be misclassified as a blob.
        let rich_prose = "凯尔希是罗德岛医疗项目领头人，拥有极其渊博的泰拉历史与源石医学知识。".repeat(20);
        let mixed_b64 = sample_entry(
            "凯尔希",
            &format!("{rich_prose}\n<!-- data:image/png;base64,{} -->", "B".repeat(1600)),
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
        // 1. Global NSFW / sensual-craft packs classify as ProceduralSkill (even if name includes `辞典`).
        let mut nsfw_entry = sample_entry("人外做爱特化", "注重触感、体温与呼吸节奏的细致刻画。");
        nsfw_entry.book_name = "人外nsfw".to_string();
        assert_eq!(
            detect_entry_role_and_audience(&nsfw_entry),
            (
                EntrySemanticRole::ProceduralSkill,
                EntryAudience::Foreground,
                None
            )
        );

        let mut adult_dict = sample_entry("常见体位与细节词库", "提供感官互动时的动词与部位细节参考。");
        adult_dict.book_name = "涅普色色辞典0.1测试版 (3)".to_string();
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
                "事件演出手册",
                "主线冲突需按起承转合三幕结构展开并在文末给出三个行动选项。",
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

        // 2. RPG / gameplay mechanics entries classify as ProceduralSkill.
        for (book, comment, content) in [
            (
                "魔龙物语",
                "【魔龙·属性学说】",
                "火、水、风、土四大元素属性存在克制循环，高阶法术需消耗双倍魔力。",
            ),
            (
                "魔龙物语",
                "[设定]:战力分级标准",
                "战力自一阶至九阶逐级递增，跨两阶交战默认压制先手判定。",
            ),
            (
                "玄渊界",
                "世界观/修炼体系",
                "炼气、筑基、金丹、元婴四境需逐层突破，每境对应独立功法上限。",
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
            ("人物档案：某角色的修炼体系与战力分级", profile_body),
            ("林清霜的修炼体系与战力分级", profile_body),
            ("[角色]:某角色（含状态栏说明）", profile_body),
            ("Character Profile: Status Bar & Turn Contract Notes", profile_body),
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
                "【魔龙·属性学说】",
                "火、水、风、土四大元素属性存在克制循环，高阶法术需消耗双倍魔力。",
            ),
            (
                "魔龙物语",
                "[设定]:战力分级标准",
                "战力自一阶至九阶逐级递增，跨两阶交战默认压制先手判定。",
            ),
            (
                "玄渊界",
                "世界观/修炼体系",
                "炼气、筑基、金丹、元婴四境需逐层突破，每境对应独立功法上限。",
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
            split_compound_world_key(" /触手，乳头|束缚/gi "),
            vec!["/触手，乳头|束缚/gi"]
        );

        // Full-width/Chinese compound key separators split cleanly and drop empty segments.
        assert_eq!(split_compound_world_key("触手，乳头"), vec!["触手", "乳头"]);
        assert_eq!(
            split_compound_world_key(" 触手 ， 乳头 、 束缚 ； 催眠 ， "),
            vec!["触手", "乳头", "束缚", "催眠"]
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
                "X-性癖大世界2.1",
                "K128 - 屌打屁股",
                "围绕对象的外貌羞红、服装凌乱、性格屈服与人际关系压迫展开细致描写。",
            ),
            (
                "_极品调教大世界书_十二卷版",
                "女仆劳动的多重束缚",
                "身穿繁复女仆服装，外貌仪态与性格在长时间家务束缚中逐步顺从，并削弱原有社交人际关系。",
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
                "X-性癖大世界2.1",
                "[角色]:阿米娅",
                "外貌：棕色长发与兔耳。\n性格：温和坚韧。\n服装：罗德岛黑色外套。",
            ),
            (
                "_极品调教大世界书_十二卷版",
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
}
