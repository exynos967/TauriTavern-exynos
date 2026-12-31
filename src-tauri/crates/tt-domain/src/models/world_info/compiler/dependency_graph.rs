//! Single-source-of-truth entity identity, normalized alias indexing, and local
//! semantic dependency graph resolution for compiled WorldInfo entries.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

use super::ambiguity::{
    KeyQuality, classify_key, is_generic_everyday_term, split_compound_world_key,
    strip_acu_meta_comment,
};
pub use super::ir::{
    CompiledDependencyEdge, CompiledEntityAlias, CompiledUnit, DEPENDENCY_CLOSURE_HIGH_CONFIDENCE,
    DEPENDENCY_UNCERTAIN_MIN_CONFIDENCE, DependencyPolarity, DependencyRelation,
    EdgeResolutionSource,
};
use crate::models::world_info::WorldEntry;

const EXACT_UNIQUE_EDGE_CONFIDENCE: f32 = 0.96;
const EXACT_AMBIGUOUS_EDGE_CONFIDENCE: f32 = 0.60;
const FUZZY_MATCH_MIN_SCORE: f32 = 0.74;
const FUZZY_MATCH_MIN_MARGIN: f32 = 0.08;
const FUZZY_CONFIDENCE_SCALE: f32 = 0.92;
const FUZZY_CONFIDENCE_CAP: f32 = 0.86;
const CONTEXT_SNIPPET_RADIUS_CHARS: usize = 40;
const SEMANTIC_WINDOW_CHARS: usize = 36;
const MAX_ACTIVATION_CONDITION_CHARS: usize = 60;
const MAX_MENTION_CJK_CHARS: usize = 24;
const MAX_MENTION_TOTAL_CHARS: usize = 48;
const MAX_ALIAS_TOTAL_CHARS: usize = 40;

const NEGATED_OR_DEPRECATED_ACTIVATION_CONFIDENCE: f32 = 0.05;
const UNCERTAIN_ACTIVATION_CONFIDENCE: f32 = 0.58;
const BARE_PROSE_ACTIVATION_CONFIDENCE: f32 = 0.60;
const BRACKET_CALLOUT_ACTIVATION_CONFIDENCE: f32 = 0.82;
const OPERATIONAL_REFERENCE_ACTIVATION_CONFIDENCE: f32 = 0.88;
const OPERATIONAL_TRIGGER_OR_REQUIRE_ACTIVATION_CONFIDENCE: f32 = 0.95;

fn default_mention_activation_confidence() -> f32 {
    0.90
}

/// Relation, polarity, activation confidence, and optional condition inferred from the clause
/// surrounding a dependency mention.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InferredDependencySemantics {
    pub relation: DependencyRelation,
    pub polarity: DependencyPolarity,
    pub activation_confidence: f32,
    pub activation_condition: String,
}

/// Unresolved or candidate dependency mention extracted from a compiled unit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateDependencyMention {
    pub mention_raw: String,
    pub mention_norm: String,
    pub relation: DependencyRelation,
    #[serde(default)]
    pub polarity: DependencyPolarity,
    #[serde(default = "default_mention_activation_confidence")]
    pub activation_confidence: f32,
    #[serde(default)]
    pub activation_condition: String,
    pub source_unit_id: String,
    pub context_snippet: String,
}

fn policy_directive_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)@@policy:\s*[a-z0-9_-]+").expect("valid policy directive regex")
    })
}

fn parenthetical_inline_alias_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)[（(]\s*(?:又称|亦称|简称|又名|别称|俗称|通称|也称|也叫|亦作|aka|a\.k\.a\.?|also\s+known\s+as)\s*[：:为作]?\s*([^）)\n]{1,64})[）)]",
        )
        .expect("valid parenthetical inline alias regex")
    })
}

fn header_inline_alias_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?im)(?:^|[\n。；;！？!（(，,\s])(?:别名|别称|又名|俗称|简称|通称|aliases?|a\.k\.a\.?)\s*[：:]\s*([^\n。！？!）)\]]{1,80})",
        )
        .expect("valid header inline alias regex")
    })
}

fn prose_inline_alias_regex() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:又称|亦称|简称|又名|俗称|也称|也叫|亦作|\baka\b|a\.k\.a\.?)\s*[：:为作]?\s*([^\n。；;！？!）)，,]{1,48})",
        )
        .expect("valid prose inline alias regex")
    })
}

fn is_cjk_char(ch: char) -> bool {
    matches!(
        ch,
        '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{3040}'..='\u{309F}'
            | '\u{30A0}'..='\u{30FF}'
            | '\u{AC00}'..='\u{D7AF}'
    )
}

fn to_halfwidth_ascii(ch: char) -> char {
    match ch {
        '\u{FF01}'..='\u{FF5E}' => char::from_u32(ch as u32 - 0xFEE0).unwrap_or(ch),
        _ => ch,
    }
}

fn is_removable_bracket_or_quote(ch: char) -> bool {
    matches!(
        ch,
        '【' | '】'
            | '《'
            | '》'
            | '「'
            | '」'
            | '『'
            | '』'
            | '['
            | ']'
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
    )
}

fn is_js_regex_literal(raw: &str) -> bool {
    let trimmed = raw.trim();
    if !trimmed.starts_with('/') || trimmed.len() < 2 {
        return false;
    }
    let Some(last_slash) = trimmed.rfind('/') else {
        return false;
    };
    if last_slash == 0 {
        return false;
    }
    let flags = &trimmed[last_slash + 1..];
    flags
        .chars()
        .all(|c| matches!(c, 'g' | 'i' | 'm' | 's' | 'u' | 'y' | 'd'))
}

fn strip_outer_brackets_and_quotes(raw: &str) -> &str {
    let mut s = raw.trim();
    loop {
        let before = s;
        s = s.trim_matches(|ch: char| ch.is_whitespace() || is_removable_bracket_or_quote(ch));
        if s == before {
            break;
        }
    }
    s
}

/// Normalizes an entity name or mention token into a canonical lookup key.
///
/// Strips ACU metadata tags and `@@policy:` directives, converts full-width ASCII to half-width,
/// removes surrounding/inner brackets and quotes (`【】`, `《》`, `「」`, `『』`, `[]`, `()`, `（）`,
/// `"`, `'`, `“`, `”`), lowercases ASCII, and collapses all Unicode whitespace (e.g.
/// `"月蚀 仪式"` -> `"月蚀仪式"`).
pub fn normalize_entity_token(raw: &str) -> String {
    let without_acu = strip_acu_meta_comment(raw);
    let without_policy = policy_directive_regex().replace_all(&without_acu, " ");
    let mut out = String::with_capacity(without_policy.len());
    for ch in without_policy.chars() {
        let mapped = to_halfwidth_ascii(ch);
        if mapped.is_whitespace()
            || matches!(mapped, '\u{200B}' | '\u{FEFF}')
            || is_removable_bracket_or_quote(mapped)
        {
            continue;
        }
        out.push(mapped.to_ascii_lowercase());
    }
    out
}

/// Removes CJK possessive/connective particles (`之`, `的`, `·`, `—`, `-`, `_`) from a normalized
/// token so classical or stylized variants (e.g. `"月蚀之仪"` -> `"月蚀仪"`) can be compared
/// systematically without domain-specific word lists.
pub fn strip_classical_particles(norm: &str) -> String {
    norm.chars()
        .filter(|ch| !matches!(ch, '之' | '的' | '·' | '・' | '—' | '–' | '-' | '_'))
        .collect()
}

fn meets_min_entity_length(norm: &str) -> bool {
    if norm.is_empty() {
        return false;
    }
    if norm.chars().all(|ch| ch.is_ascii_digit()) {
        return false;
    }
    let cjk_count = norm.chars().filter(|&ch| is_cjk_char(ch)).count();
    if cjk_count > 0 {
        return cjk_count >= 2;
    }
    let ascii_alnum = norm.chars().filter(|ch| ch.is_ascii_alphanumeric()).count();
    ascii_alnum >= 4
}

fn is_valid_entity_alias(raw: &str, norm: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || norm.is_empty() {
        return false;
    }
    if is_js_regex_literal(trimmed) {
        return false;
    }
    if trimmed.contains('｜') || trimmed.contains('|') || trimmed.contains('=') {
        return false;
    }
    if norm.chars().count() > MAX_ALIAS_TOTAL_CHARS {
        return false;
    }
    if !meets_min_entity_length(norm) {
        return false;
    }
    if is_generic_everyday_term(trimmed) || is_generic_everyday_term(norm) {
        return false;
    }
    classify_key(trimmed, 0, 0) == KeyQuality::Specific
        && classify_key(norm, 0, 0) == KeyQuality::Specific
}

fn clean_comment_for_canonical(comment: &str) -> String {
    let without_acu = strip_acu_meta_comment(comment);
    let without_policy = policy_directive_regex().replace_all(&without_acu, " ");
    let without_parenthetical_alias =
        parenthetical_inline_alias_regex().replace_all(&without_policy, " ");
    let collapsed = without_parenthetical_alias
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    strip_outer_brackets_and_quotes(&collapsed).to_string()
}

fn extract_inline_alias_candidates(text: &str) -> Vec<String> {
    let mut candidates = Vec::new();
    let mut push_segment = |segment: &str| {
        for piece in segment.split(['、', '/', '；', ';', '或']) {
            let cleaned = strip_outer_brackets_and_quotes(piece);
            if cleaned.is_empty() || cleaned.chars().count() > 28 {
                continue;
            }
            if cleaned.contains('｜') || cleaned.contains('|') || cleaned.contains('=') {
                continue;
            }
            candidates.push(cleaned.to_string());
        }
    };

    for caps in parenthetical_inline_alias_regex().captures_iter(text) {
        if let Some(m) = caps.get(1) {
            push_segment(m.as_str());
        }
    }
    for caps in header_inline_alias_regex().captures_iter(text) {
        if let Some(m) = caps.get(1) {
            for item in m.as_str().split(['，', ',']) {
                push_segment(item);
            }
        }
    }
    for caps in prose_inline_alias_regex().captures_iter(text) {
        if let Some(m) = caps.get(1) {
            push_segment(m.as_str());
        }
    }
    candidates
}

fn is_synthetic_unit_suffix(suffix: &str, facet: &str) -> bool {
    let trimmed = suffix.trim();
    if let Some((head, num)) = trimmed.rsplit_once('#') {
        let head_trimmed = head.trim();
        if !num.is_empty()
            && num.chars().all(|c| c.is_ascii_digit())
            && (head_trimmed.eq_ignore_ascii_case(facet.trim())
                || matches!(
                    head_trimmed.to_ascii_lowercase().as_str(),
                    "core"
                        | "section"
                        | "part"
                        | "chunk"
                        | "rule"
                        | "mechanics"
                        | "contract"
                        | "style_rule"
                        | "sensory_rule"
                ))
        {
            return true;
        }
    }
    false
}

fn clean_unit_heading_for_alias(raw: &str) -> String {
    let stripped = raw.trim().trim_start_matches('#').trim();
    clean_comment_for_canonical(stripped)
}

/// Extracts the canonical entity name and deduplicated normalized alias index for `entry` and its
/// compiled `units`.
///
/// Entry-level sources (`comment` -> `key` -> `secondary_key` -> `inline_alias`) emit aliases with
/// `unit_id = ""`. When `units.len() > 1`, each unit ALSO emits unit-scoped aliases (`unit_id =
/// unit.unit_id`) from its heading (`unit.title`, cleanly stripping `local_compiler`'s
/// `"{entity} · "` prefix and skipping synthetic `"{facet} #{n}"` fallback titles) and inline
/// alias declarations in `unit.compact_text` and its entry source slice.
///
/// Deduplicates by `(book_name, uid, unit_id, alias_norm)` while filtering generic terms,
/// non-specific keys, JS regex literals, and ultra-short noise (`< 2` CJK or `< 4` ASCII chars).
pub fn extract_entry_entity_aliases(
    entry: &WorldEntry,
    units: &[CompiledUnit],
) -> (String, Vec<CompiledEntityAlias>) {
    let cleaned_comment = clean_comment_for_canonical(&entry.comment);
    let comment_norm = normalize_entity_token(&cleaned_comment);

    let first_specific_primary_key = entry
        .keys
        .iter()
        .flat_map(|raw| split_compound_world_key(raw))
        .find_map(|seg| {
            let clean_seg = strip_outer_brackets_and_quotes(seg);
            let norm = normalize_entity_token(clean_seg);
            is_valid_entity_alias(clean_seg, &norm).then(|| clean_seg.to_string())
        });

    let first_specific_secondary_key = entry
        .secondary_keys
        .iter()
        .flat_map(|raw| split_compound_world_key(raw))
        .find_map(|seg| {
            let clean_seg = strip_outer_brackets_and_quotes(seg);
            let norm = normalize_entity_token(clean_seg);
            is_valid_entity_alias(clean_seg, &norm).then(|| clean_seg.to_string())
        });

    let canonical_name = if is_valid_entity_alias(&cleaned_comment, &comment_norm) {
        cleaned_comment.clone()
    } else if let Some(key) = first_specific_primary_key {
        key
    } else if let Some(key) = first_specific_secondary_key {
        key
    } else if !cleaned_comment.is_empty() {
        cleaned_comment.clone()
    } else {
        format!("{}#{}", entry.book_name, entry.uid)
    };
    let canonical_norm = normalize_entity_token(&canonical_name);

    let mut seen_unit_norms = HashSet::<(String, String)>::new();
    let mut aliases = Vec::<CompiledEntityAlias>::new();

    let mut try_push = |unit_id: &str, raw: &str, source: &str| {
        let cleaned_raw = strip_outer_brackets_and_quotes(raw);
        let norm = normalize_entity_token(cleaned_raw);
        if !is_valid_entity_alias(cleaned_raw, &norm) {
            return;
        }
        if seen_unit_norms.insert((unit_id.to_string(), norm.clone())) {
            aliases.push(CompiledEntityAlias {
                book_name: entry.book_name.clone(),
                uid: entry.uid,
                unit_id: unit_id.to_string(),
                canonical_name: canonical_name.clone(),
                alias_raw: cleaned_raw.to_string(),
                alias_norm: norm,
                alias_source: source.to_string(),
            });
        }
    };

    // 1. Entry comment (entry-level, unit_id = "")
    if !cleaned_comment.is_empty() {
        try_push("", &cleaned_comment, "comment");
    }

    // 2. Primary keys (split compound CJK lists)
    for raw_key in &entry.keys {
        for seg in split_compound_world_key(raw_key) {
            try_push("", seg, "key");
        }
    }

    // 3. Secondary keys (split compound CJK lists)
    for raw_key in &entry.secondary_keys {
        for seg in split_compound_world_key(raw_key) {
            try_push("", seg, "secondary_key");
        }
    }

    // 4. Inline alias declarations in comment and content (or l1_card when content is unloaded)
    for candidate in extract_inline_alias_candidates(&entry.comment) {
        try_push("", &candidate, "inline_alias");
    }
    if !entry.content.is_empty() {
        for candidate in extract_inline_alias_candidates(&entry.content) {
            try_push("", &candidate, "inline_alias");
        }
    } else if !entry.l1_card.is_empty() {
        for candidate in extract_inline_alias_candidates(&entry.l1_card) {
            try_push("", &candidate, "inline_alias");
        }
    }

    // 5. Unit-scoped aliases for multi-unit entries (anchored to `unit.unit_id`).
    if units.len() > 1 {
        let mut title_prefix_counts = HashMap::<String, usize>::new();
        for unit in units {
            if let Some((left, _)) = unit.title.split_once(" · ") {
                let left_norm = normalize_entity_token(left);
                if !left_norm.is_empty() {
                    *title_prefix_counts.entry(left_norm).or_insert(0) += 1;
                }
            }
        }

        for unit in units {
            let uid_str = unit.unit_id.trim();
            if uid_str.is_empty() {
                continue;
            }

            let raw_title = unit.title.trim();
            if !raw_title.is_empty() {
                if let Some((left, right)) = raw_title.split_once(" · ") {
                    let left_norm = normalize_entity_token(left);
                    let is_entry_prefix = (!comment_norm.is_empty() && left_norm == comment_norm)
                        || (!canonical_norm.is_empty() && left_norm == canonical_norm)
                        || title_prefix_counts.get(&left_norm).copied().unwrap_or(0) >= 2;
                    if is_entry_prefix {
                        if !is_synthetic_unit_suffix(right, &unit.facet) {
                            let cleaned_heading = clean_unit_heading_for_alias(right);
                            try_push(uid_str, &cleaned_heading, "unit_title");
                            for candidate in extract_inline_alias_candidates(right) {
                                try_push(uid_str, &candidate, "unit_inline_alias");
                            }
                        }
                    } else if !is_synthetic_unit_suffix(raw_title, &unit.facet) {
                        let cleaned_heading = clean_unit_heading_for_alias(raw_title);
                        try_push(uid_str, &cleaned_heading, "unit_title");
                        for candidate in extract_inline_alias_candidates(raw_title) {
                            try_push(uid_str, &candidate, "unit_inline_alias");
                        }
                    }
                } else if !is_synthetic_unit_suffix(raw_title, &unit.facet) {
                    let cleaned_heading = clean_unit_heading_for_alias(raw_title);
                    try_push(uid_str, &cleaned_heading, "unit_title");
                    for candidate in extract_inline_alias_candidates(raw_title) {
                        try_push(uid_str, &candidate, "unit_inline_alias");
                    }
                }
            }

            if !unit.compact_text.is_empty() {
                for candidate in extract_inline_alias_candidates(&unit.compact_text) {
                    try_push(uid_str, &candidate, "unit_inline_alias");
                }
            }
            if !entry.content.is_empty()
                && let Some(slice) = unit.source_span().extract_slice(&entry.content)
            {
                for candidate in extract_inline_alias_candidates(slice) {
                    try_push(uid_str, &candidate, "unit_inline_alias");
                }
            }
        }
    }

    (canonical_name, aliases)
}

fn is_hard_clause_delimiter(ch: char) -> bool {
    matches!(
        ch,
        '，' | ','
            | '。'
            | '；'
            | ';'
            | '：'
            | ':'
            | '、'
            | '！'
            | '!'
            | '？'
            | '?'
            | '\n'
            | '\r'
            | '（'
            | '('
            | '）'
            | ')'
            | '【'
            | '】'
            | '《'
            | '》'
            | '「'
            | '」'
            | '『'
            | '』'
            | '['
            | ']'
            | '｜'
            | '|'
            | '='
    )
}

fn extract_context_snippet(text: &str, byte_start: usize, byte_end: usize) -> String {
    let clamped_start = byte_start.min(text.len());
    let clamped_end = byte_end.clamp(clamped_start, text.len());

    let mut win_start = clamped_start;
    let mut left_chars = 0usize;
    for (idx, _) in text[..clamped_start].char_indices().rev() {
        win_start = idx;
        left_chars += 1;
        if left_chars >= CONTEXT_SNIPPET_RADIUS_CHARS {
            break;
        }
    }

    let mut win_end = clamped_end;
    let mut right_chars = 0usize;
    for (rel_idx, ch) in text[clamped_end..].char_indices() {
        win_end = clamped_end + rel_idx + ch.len_utf8();
        right_chars += 1;
        if right_chars >= CONTEXT_SNIPPET_RADIUS_CHARS {
            break;
        }
    }

    text[win_start..win_end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

const TRIGGERS_VERBS_CJK: &[&str] = &[
    "唤醒", "触发", "激活", "启动", "引起", "引发", "导致", "引动", "牵动", "唤起", "开启", "解封",
    "苏醒", "进入", "陷入", "转为",
];
const POST_NOMINAL_TRIGGERS_VERBS_CJK: &[&str] = &[
    "苏醒", "觉醒", "启动", "触发", "激活", "运转", "发动", "降临", "展开", "爆发",
];
const POST_NOMINAL_INTRANSITIVE_TRIGGERS_CJK: &[&str] = &["苏醒", "运转", "降临", "爆发"];
const POST_NOMINAL_TRIGGERS_VERBS_EN: &[&str] = &[
    "awakens",
    "activates",
    "triggers",
    "awaken",
    "activate",
    "trigger",
];
const POST_NOMINAL_HEAD_MAX_CJK_CHARS: usize = 10;
const POST_NOMINAL_HEAD_MAX_EN_CHARS: usize = 28;
const TRIGGERS_VERBS_EN: &[&str] = &[
    "triggers",
    "activates",
    "awakens",
    "causes",
    "trigger",
    "activate",
    "awaken",
    "cause",
];

const REQUIRES_VERBS_CJK: &[&str] = &[
    "必须进行",
    "须进行",
    "需要",
    "要求",
    "执行",
    "进行",
    "检定",
    "结算",
    "核对",
    "对照",
];
const REQUIRES_VERBS_SEMANTIC_EXTRA_CJK: &[&str] = &["必须", "方能", "唯有"];
const REQUIRES_VERBS_EN: &[&str] = &["must perform", "requires", "require"];

const REFERENCES_VERBS_CJK: &[&str] = &["详见", "参见", "依照", "依据", "遵循", "参考", "见", "按"];
const REFERENCES_VERBS_EN: &[&str] = &["refer to", "see", "per"];

const SUPERSEDES_VERBS_CJK: &[&str] = &["取代", "替代", "覆盖", "替换", "废止"];
const SUPERSEDES_VERBS_EN: &[&str] = &["supersedes", "overrides", "replaces"];

const OBSOLESCENCE_CUES_CJK: &[&str] = &[
    "已废止",
    "已废弃",
    "已作废",
    "已废除",
    "已失效",
    "已取消",
    "已删除",
    "已移除",
    "不再使用",
    "不再适用",
    "已被取代",
    "被取代",
    "旧版",
    "废弃的",
    "过时的",
    "取代",
    "替代",
    "废止",
    "废弃",
    "作废",
    "废除",
];
const OBSOLESCENCE_CUES_EN: &[&str] = &[
    "deprecated",
    "obsolete",
    "abolished",
    "superseded",
    "no longer applies",
    "no longer used",
    "retired",
    "replaced by",
    "supersedes",
    "overrides",
    "replaces",
];

const DOUBLE_NEGATION_CUES_CJK: &[&str] = &[
    "不得不",
    "无不",
    "未尝不",
    "并非不",
    "不会不",
    "不是不",
    "绝非不",
];
const DOUBLE_NEGATION_CUES_EN: &[&str] = &["not without"];

const EXCEPTION_CUES_CJK: &[&str] = &["除非"];
const EXCEPTION_CUES_EN: &[&str] = &["unless"];

const NEGATION_PREFIX_CUES_CJK: &[&str] = &[
    "绝不",
    "绝对不",
    "并不会",
    "不会",
    "不再",
    "并非",
    "并不是",
    "无法",
    "不能",
    "不可",
    "禁止",
    "严禁",
    "切勿",
    "无需",
    "不需要",
    "不必",
    "无权",
    "阻止",
    "免疫",
    "免于",
    "并未",
    "从不",
    "永不",
];
const NEGATION_PREFIX_CUES_EN: &[&str] = &[
    "never",
    "cannot",
    "can't",
    "won't",
    "will not",
    "does not",
    "do not",
    "without triggering",
    "fails to",
    "incapable of",
    "not trigger",
    "not activate",
];

const NEGATION_SUFFIX_CUES_CJK: &[&str] = &[
    "不会触发",
    "不会生效",
    "不生效",
    "无效",
    "不适用",
    "不会启动",
    "无法启动",
    "不会引发",
    "不会苏醒",
    "无法苏醒",
    "不会觉醒",
    "无法觉醒",
    "不会激活",
    "无法激活",
];
const NEGATION_SUFFIX_CUES_EN: &[&str] = &[
    "does not apply",
    "will not trigger",
    "has no effect",
    "does not awaken",
    "will not awaken",
    "does not activate",
    "will not activate",
];

const SPECULATIVE_CUES_CJK: &[&str] = &[
    "或许",
    "也许",
    "可能",
    "未必",
    "有概率",
    "传闻",
    "传说",
    "据说",
    "曾经",
    "历史上",
    "仅限特定",
];
const SPECULATIVE_CUES_EN: &[&str] = &[
    "may",
    "might",
    "maybe",
    "possibly",
    "rumored",
    "legend",
    "historically",
];

fn is_sentence_break(ch: char) -> bool {
    matches!(
        ch,
        '。' | '！' | '!' | '？' | '?' | '；' | ';' | '\n' | '\r'
    )
}

fn is_clause_break(ch: char) -> bool {
    is_sentence_break(ch) || matches!(ch, '，' | ',')
}

fn slice_trailing_chars(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 || text.is_empty() {
        return "";
    }
    let start = text
        .char_indices()
        .rev()
        .nth(max_chars.saturating_sub(1))
        .map(|(idx, _)| idx)
        .unwrap_or(0);
    &text[start..]
}

fn slice_leading_chars(text: &str, max_chars: usize) -> &str {
    if max_chars == 0 || text.is_empty() {
        return "";
    }
    match text.char_indices().nth(max_chars) {
        Some((end, _)) => &text[..end],
        None => text,
    }
}

fn normalize_ascii_for_cue_match(text: &str) -> String {
    text.replace(['’', '‘'], "'").to_ascii_lowercase()
}

fn clip_suffix_for_self_status(suffix_window: &str) -> &str {
    let mut best_end = suffix_window.len();
    const CJK_DOWNSTREAM: &[&str] = &[
        "之后", "以后", "后", "并且", "并将", "并使", "并", "从而", "进而", "以便", "导致", "使其",
        "令其", "让其", "使之", "令之",
    ];
    for marker in CJK_DOWNSTREAM {
        if let Some(pos) = suffix_window.find(marker)
            && pos < best_end
        {
            best_end = pos;
        }
    }
    let lower = normalize_ascii_for_cue_match(suffix_window);
    const EN_DOWNSTREAM: &[&str] = &[" which ", " causing ", " making ", " leaving ", " so that "];
    for marker in EN_DOWNSTREAM {
        if let Some(pos) = lower.find(marker)
            && pos < best_end
            && suffix_window.is_char_boundary(pos)
        {
            best_end = pos;
        }
    }
    suffix_window[..best_end].trim()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LocalVerbPolarity {
    Affirmative,
    Negated,
    Uncertain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ExplicitVerbMatch {
    relation: DependencyRelation,
    local_polarity: LocalVerbPolarity,
}

fn combine_local_polarities(a: LocalVerbPolarity, b: LocalVerbPolarity) -> LocalVerbPolarity {
    match (a, b) {
        (LocalVerbPolarity::Uncertain, _) | (_, LocalVerbPolarity::Uncertain) => {
            LocalVerbPolarity::Uncertain
        }
        (LocalVerbPolarity::Negated, LocalVerbPolarity::Negated) => LocalVerbPolarity::Uncertain,
        (LocalVerbPolarity::Negated, LocalVerbPolarity::Affirmative)
        | (LocalVerbPolarity::Affirmative, LocalVerbPolarity::Negated) => {
            LocalVerbPolarity::Negated
        }
        (LocalVerbPolarity::Affirmative, LocalVerbPolarity::Affirmative) => {
            LocalVerbPolarity::Affirmative
        }
    }
}

fn ends_with_ascii_word(text_lower: &str, word: &str) -> bool {
    let Some(before) = text_lower.strip_suffix(word) else {
        return false;
    };
    before
        .as_bytes()
        .last()
        .is_none_or(|b| !b.is_ascii_alphanumeric())
}

fn starts_with_ascii_word(text_lower: &str, word: &str) -> bool {
    let Some(after) = text_lower.strip_prefix(word) else {
        return false;
    };
    after
        .as_bytes()
        .first()
        .is_none_or(|b| !b.is_ascii_alphanumeric())
}

fn strip_trailing_ascii_word<'a>(text_lower: &'a str, word: &str) -> Option<&'a str> {
    let before = text_lower.strip_suffix(word)?;
    if before
        .as_bytes()
        .last()
        .is_none_or(|b| !b.is_ascii_alphanumeric())
    {
        Some(before.trim_end())
    } else {
        None
    }
}

fn is_cjk_non_negation_single_char(neg_char: char, before_neg: &str) -> bool {
    match neg_char {
        '没' => {
            // Verb homographs ending in '没' (e.g. "沉没导致", "淹没引发", "出没引起").
            const NON_NEG_MEI_PRECEDING: &[char] = &[
                '沉', '淹', '覆', '埋', '湮', '出', '隐', '吞', '陷', '沦', '陨', '消', '昏',
            ];
            before_neg
                .chars()
                .next_back()
                .is_some_and(|c| NON_NEG_MEI_PRECEDING.contains(&c))
        }
        '非' => {
            // Affirmative/noun compounds ending in '非' (e.g. "无非", "是非", "南非").
            const NON_NEG_FEI_PRECEDING: &[char] =
                &['无', '是', '生', '南', '北', '东', '西', '中', '亚'];
            before_neg
                .chars()
                .next_back()
                .is_some_and(|c| NON_NEG_FEI_PRECEDING.contains(&c))
        }
        '无' => {
            // Fantasy/noun compounds ending in '无' (e.g. "虚无唤醒", "归无", "化无").
            const NON_NEG_WU_PRECEDING: &[char] = &['虚', '归', '化', '太'];
            before_neg
                .chars()
                .next_back()
                .is_some_and(|c| NON_NEG_WU_PRECEDING.contains(&c))
        }
        _ => false,
    }
}

fn classify_tight_cjk_verb_negation(before_verb: &str) -> LocalVerbPolarity {
    let trimmed = before_verb.trim_end();
    if trimmed.is_empty() {
        return LocalVerbPolarity::Affirmative;
    }

    // 1. Double-negation and rhetorical compounds immediately before the verb route to
    //    `Uncertain` (0.58) instead of false `Negated` suppression.
    const UNCERTAIN_DIRECT_SUFFIXES: &[&str] = &[
        "不得不",
        "不能不",
        "不可不",
        "不会不",
        "并非不",
        "不是不",
        "绝非不",
        "未尝不",
        "无所不",
        "无不",
        "莫不",
        "何尝不",
        "岂能不",
        "怎能不",
        "怎么不",
        "为何不",
        "为什么不",
        "岂不",
        "焉不",
        "安不",
        "要不",
        "岂非",
        "莫非",
        "岂无",
        "有无",
        "有没有",
        "并非未",
        "不是未",
        "绝非未",
        "不会未",
        "并非没",
        "不是没",
        "绝非没",
        "不会没",
        "并非没有",
        "不是没有",
        "绝非没有",
        "不会没有",
        "未尝没有",
        "若非",
        "如非",
        "除非",
    ];
    if UNCERTAIN_DIRECT_SUFFIXES
        .iter()
        .any(|&suffix| trimmed.ends_with(suffix))
        || (trimmed.ends_with("何不") && !trimmed.ends_with("任何不"))
    {
        return LocalVerbPolarity::Uncertain;
    }

    // 2. Match a tight single/compound CJK negation directly governing the verb.
    const COMPOUND_NEGATIONS: &[&str] = &[
        "绝对不",
        "并不会",
        "不需要",
        "并不是",
        "尚未",
        "并未",
        "还未",
        "仍未",
        "从未",
        "绝未",
        "暂未",
        "未曾",
        "不曾",
        "未能",
        "没能",
        "没有",
        "不再",
        "绝不",
        "决不",
        "不会",
        "无法",
        "不能",
        "不可",
        "不必",
        "不需",
        "不须",
        "不用",
        "无需",
        "无须",
        "无权",
        "并非",
        "绝非",
        "决非",
        "从不",
        "永不",
        "禁止",
        "严禁",
        "切勿",
        "切莫",
        "阻止",
        "免于",
    ];

    let matched_before_neg: Option<&str> = COMPOUND_NEGATIONS
        .iter()
        .find_map(|&neg| trimmed.strip_suffix(neg))
        .or_else(|| {
            for neg_ch in ['不', '未', '没', '非', '无'] {
                if let Some(before) = trimmed.strip_suffix(neg_ch) {
                    if !is_cjk_non_negation_single_char(neg_ch, before) {
                        return Some(before);
                    }
                    return None;
                }
            }
            None
        });

    let Some(before_neg) = matched_before_neg else {
        return LocalVerbPolarity::Affirmative;
    };

    // 3. Guard conditional negation ("如果不...", "若不...", "如不...", "只要不...", "除非不...")
    //    and multi-token double/rhetorical negation ("并非不会...", "不是无法...", "绝非不能...").
    let before_neg = before_neg.trim_end();
    const CONDITIONAL_OR_DOUBLE_BEFORE_NEG: &[&str] = &[
        "如果",
        "倘若",
        "假如",
        "只要",
        "一旦",
        "除非",
        "若",
        "如",
        "并非",
        "不是",
        "绝非",
        "未尝",
        "岂能",
        "怎能",
        "怎么",
        "为何",
        "为什么",
        "何尝",
        "岂",
    ];
    if CONDITIONAL_OR_DOUBLE_BEFORE_NEG
        .iter()
        .any(|&prefix| before_neg.ends_with(prefix))
    {
        return LocalVerbPolarity::Uncertain;
    }

    LocalVerbPolarity::Negated
}

fn classify_tight_en_verb_negation(before_verb_lower: &str) -> LocalVerbPolarity {
    let trimmed = before_verb_lower.trim_end();
    if trimmed.is_empty() {
        return LocalVerbPolarity::Affirmative;
    }

    const EN_UNCERTAIN_DIRECT: &[&str] = &[
        "not without",
        "why not",
        "cannot not",
        "can't not",
        "never not",
        "not never",
        "never fails to",
        "never fail to",
        "does not fail to",
        "doesn't fail to",
        "do not fail to",
        "don't fail to",
        "not unable to",
    ];
    if EN_UNCERTAIN_DIRECT
        .iter()
        .any(|&phrase| ends_with_ascii_word(trimmed, phrase))
    {
        return LocalVerbPolarity::Uncertain;
    }

    const EN_DIRECT_NEGATIONS: &[&str] = &[
        "will not",
        "does not",
        "do not",
        "did not",
        "would not",
        "should not",
        "could not",
        "must not",
        "fails to",
        "fail to",
        "failed to",
        "failing to",
        "unable to",
        "incapable of",
        "not to",
        "never to",
        "cannot",
        "can't",
        "won't",
        "doesn't",
        "don't",
        "didn't",
        "wouldn't",
        "shouldn't",
        "couldn't",
        "mustn't",
        "isn't",
        "aren't",
        "wasn't",
        "weren't",
        "hasn't",
        "haven't",
        "hadn't",
        "never",
        "without",
        "no",
        "not",
    ];
    let Some(before_neg) = EN_DIRECT_NEGATIONS
        .iter()
        .find_map(|&neg| strip_trailing_ascii_word(trimmed, neg))
    else {
        return LocalVerbPolarity::Affirmative;
    };

    const EN_UNCERTAIN_BEFORE_NEG: &[&str] = &[
        "not", "never", "neither", "nor", "no", "cannot", "can't", "if", "unless",
    ];
    if EN_UNCERTAIN_BEFORE_NEG
        .iter()
        .any(|&prefix| ends_with_ascii_word(before_neg, prefix))
    {
        return LocalVerbPolarity::Uncertain;
    }

    LocalVerbPolarity::Negated
}

fn is_cjk_obsolescence_occurrence_negated(before_cue: &str) -> bool {
    let trimmed = before_cue.trim_end();
    if trimmed.is_empty() {
        return false;
    }

    // Strip optional passive / perfective bridges directly before the obsolescence cue
    // (e.g. "尚未被取代" -> "尚未" before "取代", "并非已废弃" -> "并非", "未被废止" -> "未").
    let mut base = trimmed;
    loop {
        let next = base
            .strip_suffix('被')
            .or_else(|| base.strip_suffix("遭到"))
            .or_else(|| base.strip_suffix("受到"))
            .or_else(|| base.strip_suffix("已经"))
            .or_else(|| base.strip_suffix('已'))
            .map(str::trim_end);
        match next {
            Some(stripped) if stripped != base => base = stripped,
            _ => break,
        }
    }

    let ends_with_neg = |s: &str| -> bool {
        if s.is_empty() {
            return false;
        }
        const COMPOUND_OBS_NEGATIONS: &[&str] = &[
            "尚未", "并未", "还未", "仍未", "从未", "绝未", "暂未", "不曾", "未曾", "没有", "并非",
            "不是", "绝非", "不再", "不会", "无法", "不能", "不可", "绝不", "决不", "切勿", "禁止",
            "严禁",
        ];
        if COMPOUND_OBS_NEGATIONS.iter().any(|&neg| s.ends_with(neg)) {
            return true;
        }
        for neg_ch in ['未', '不', '没', '非', '无'] {
            if let Some(before) = s.strip_suffix(neg_ch) {
                return !is_cjk_non_negation_single_char(neg_ch, before);
            }
        }
        false
    };

    ends_with_neg(trimmed) || ends_with_neg(base)
}

fn is_en_obsolescence_occurrence_negated(before_cue_lower: &str) -> bool {
    let trimmed = before_cue_lower.trim_end();
    if trimmed.is_empty() {
        return false;
    }

    // Handle hyphenated negation prefixes immediately before the cue (e.g. "un-deprecated").
    if let Some(before_hyphen) = trimmed.strip_suffix('-') {
        let before_hyphen = before_hyphen.trim_end();
        if ends_with_ascii_word(before_hyphen, "un") || ends_with_ascii_word(before_hyphen, "non") {
            return true;
        }
    }

    // Strip optional passive/aspect adverbs directly preceding the cue (e.g. "not yet deprecated",
    // "has not been superseded", "never been retired").
    let mut base = trimmed;
    loop {
        let next = strip_trailing_ascii_word(base, "been")
            .or_else(|| strip_trailing_ascii_word(base, "be"))
            .or_else(|| strip_trailing_ascii_word(base, "being"))
            .or_else(|| strip_trailing_ascii_word(base, "yet"))
            .or_else(|| strip_trailing_ascii_word(base, "ever"));
        match next {
            Some(stripped) if stripped != base => base = stripped,
            _ => break,
        }
    }

    const EN_OBS_NEGATIONS: &[&str] = &[
        "no longer",
        "not",
        "never",
        "neither",
        "nor",
        "un",
        "non",
        "without",
        "cannot",
        "can't",
        "won't",
        "doesn't",
        "don't",
        "didn't",
        "isn't",
        "aren't",
        "wasn't",
        "weren't",
        "hasn't",
        "haven't",
        "hadn't",
    ];
    EN_OBS_NEGATIONS
        .iter()
        .any(|&neg| ends_with_ascii_word(trimmed, neg) || ends_with_ascii_word(base, neg))
}

fn contains_obsolescence_cue(text: &str, text_lower: &str) -> bool {
    for &cue in OBSOLESCENCE_CUES_CJK {
        let mut search_from = 0usize;
        while let Some(rel) = text[search_from..].find(cue) {
            let pos = search_from + rel;
            search_from = pos + cue.len();
            if !is_cjk_obsolescence_occurrence_negated(&text[..pos]) {
                return true;
            }
        }
    }

    let bytes = text_lower.as_bytes();
    for &cue in OBSOLESCENCE_CUES_EN {
        let mut search_from = 0usize;
        while let Some(rel) = text_lower[search_from..].find(cue) {
            let pos = search_from + rel;
            let after_idx = pos + cue.len();
            search_from = pos + 1;
            let before_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
            let after_ok = after_idx >= bytes.len() || !bytes[after_idx].is_ascii_alphanumeric();
            if before_ok && after_ok && !is_en_obsolescence_occurrence_negated(&text_lower[..pos]) {
                return true;
            }
        }
    }
    false
}

fn contains_cjk_prefix_negation(prefix_window: &str) -> bool {
    for &cue in NEGATION_PREFIX_CUES_CJK {
        let mut search_from = 0usize;
        while let Some(rel) = prefix_window[search_from..].find(cue) {
            let pos = search_from + rel;
            search_from = pos + cue.len();
            let after = prefix_window[search_from..].trim_start();
            let mut after_base = after;
            loop {
                let next = after_base
                    .strip_prefix('被')
                    .or_else(|| after_base.strip_prefix("遭到"))
                    .or_else(|| after_base.strip_prefix("受到"))
                    .or_else(|| after_base.strip_prefix("已经"))
                    .or_else(|| after_base.strip_prefix('已'))
                    .map(str::trim_start);
                match next {
                    Some(stripped) if stripped != after_base => after_base = stripped,
                    _ => break,
                }
            }
            // Do not treat negation of an obsolescence cue (e.g. "并未废弃的", "并非旧版") as
            // negating the entity itself.
            let negates_obsolescence = OBSOLESCENCE_CUES_CJK
                .iter()
                .any(|&obs| after.starts_with(obs) || after_base.starts_with(obs));
            if !negates_obsolescence {
                return true;
            }
        }
    }
    false
}

fn contains_en_prefix_negation(prefix_window_lower: &str) -> bool {
    let bytes = prefix_window_lower.as_bytes();
    for &cue in NEGATION_PREFIX_CUES_EN {
        let mut search_from = 0usize;
        while let Some(rel) = prefix_window_lower[search_from..].find(cue) {
            let pos = search_from + rel;
            let after_idx = pos + cue.len();
            search_from = pos + 1;
            let before_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
            let after_ok = after_idx >= bytes.len() || !bytes[after_idx].is_ascii_alphanumeric();
            if !before_ok || !after_ok {
                continue;
            }
            let mut after_base = prefix_window_lower[after_idx..].trim_start();
            loop {
                let next = ["been", "be", "being", "yet", "ever"]
                    .iter()
                    .find_map(|&w| {
                        starts_with_ascii_word(after_base, w)
                            .then(|| after_base[w.len()..].trim_start())
                    });
                match next {
                    Some(stripped) if stripped != after_base => after_base = stripped,
                    _ => break,
                }
            }
            let negates_obsolescence = OBSOLESCENCE_CUES_EN
                .iter()
                .chain(["supersede", "override", "replace"].iter())
                .any(|&obs| starts_with_ascii_word(after_base, obs));
            if !negates_obsolescence {
                return true;
            }
        }
    }
    false
}

fn contains_any_cjk(text: &str, cues: &[&str]) -> bool {
    cues.iter().any(|&cue| text.contains(cue))
}

fn contains_any_ascii_cue(text_lower: &str, cues: &[&str]) -> bool {
    cues.iter()
        .any(|&cue| find_last_ascii_word(text_lower, cue).is_some())
}

fn truncate_condition_snippet(raw: &str) -> String {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    let trimmed = collapsed.trim_matches(|ch: char| {
        ch.is_whitespace()
            || matches!(
                ch,
                '，' | ',' | '：' | ':' | '、' | '；' | ';' | '。' | '！' | '!' | '？' | '?'
            )
    });
    if trimmed.is_empty() {
        return String::new();
    }
    slice_leading_chars(trimmed, MAX_ACTIVATION_CONDITION_CHARS).to_string()
}

fn extract_positive_condition(prefix_sentence: &str, prefix_clause: &str) -> String {
    const LEADING_COND_CJK: &[&str] = &[
        "只有在",
        "只有当",
        "仅当",
        "如果",
        "倘若",
        "假如",
        "一旦",
        "每当",
        "若",
        "当",
    ];
    const LEADING_COND_EN: &[&str] = &["only when", "only if", "whenever", "when", "if"];

    // 1. Check a preceding clause in the same sentence separated by comma (e.g. "银匕沾染鲜血时，会立刻唤醒").
    if prefix_sentence.len() > prefix_clause.len() {
        let before_clause = prefix_sentence[..prefix_sentence.len() - prefix_clause.len()]
            .trim_end_matches(|ch: char| ch.is_whitespace() || matches!(ch, '，' | ','));
        let cond_clause = before_clause
            .rsplit(['，', ','])
            .next()
            .unwrap_or(before_clause)
            .trim();
        let cond_lower = normalize_ascii_for_cue_match(cond_clause);
        let has_leading_cjk = LEADING_COND_CJK.iter().any(|&m| cond_clause.starts_with(m));
        let has_leading_en = LEADING_COND_EN.iter().any(|&m| {
            cond_lower.starts_with(m)
                && cond_lower
                    .as_bytes()
                    .get(m.len())
                    .is_some_and(|b| !b.is_ascii_alphanumeric())
        });
        let has_temporal_suffix = cond_clause.ends_with("之时")
            || cond_clause.ends_with("之际")
            || cond_clause.ends_with("条件下")
            || cond_clause.ends_with("情况下")
            || (cond_clause.ends_with('时') && cond_clause.chars().count() >= 3);

        if (has_leading_cjk || has_leading_en || has_temporal_suffix)
            && cond_clause.chars().count() >= 2
        {
            return truncate_condition_snippet(cond_clause);
        }
    }

    // 2. Check inline conditional inside `prefix_clause` (e.g. "若银匕沾血则唤醒" / "仅当满月时才会启动").
    const INLINE_COND_CJK: &[&str] = &[
        "只有在",
        "只有当",
        "仅当",
        "如果",
        "倘若",
        "假如",
        "一旦",
        "每当",
        "若",
    ];
    const CONSEQUENCE_CUTS_CJK: &[&str] = &[
        "则会",
        "才会",
        "方能",
        "会立刻",
        "将立刻",
        "立刻",
        "则",
        "就",
        "便",
        "才",
        "会",
        "将",
        "必须",
        "需要",
        "唤醒",
        "触发",
        "启动",
        "激活",
    ];
    for &marker in INLINE_COND_CJK {
        if let Some(pos) = prefix_clause.find(marker) {
            let candidate = &prefix_clause[pos..];
            let body_start = marker.len();
            let mut cut_at = candidate.len();
            for &cut in CONSEQUENCE_CUTS_CJK {
                if let Some(rel) = candidate[body_start..].find(cut) {
                    let abs = body_start + rel;
                    if abs > body_start && abs < cut_at {
                        cut_at = abs;
                    }
                }
            }
            let cond = candidate[..cut_at].trim();
            if cond.chars().count() > marker.chars().count() + 1 {
                return truncate_condition_snippet(cond);
            }
        }
    }

    let clause_lower = normalize_ascii_for_cue_match(prefix_clause);
    for &marker in LEADING_COND_EN {
        if let Some(pos) = find_last_ascii_word(&clause_lower, marker)
            && prefix_clause.is_char_boundary(pos)
        {
            let candidate = prefix_clause[pos..].trim();
            if candidate.len() > marker.len() + 2 {
                return truncate_condition_snippet(candidate);
            }
        }
    }

    String::new()
}

fn extract_uncertain_condition(
    prefix_sentence: &str,
    prefix_clause: &str,
    suffix_sentence: &str,
) -> String {
    if let Some(pos) = prefix_sentence.find("除非") {
        let rest = &prefix_sentence[pos..];
        let end = rest.find(['，', ',']).unwrap_or(rest.len());
        return truncate_condition_snippet(&rest[..end]);
    }
    if let Some(pos) = suffix_sentence.find("除非") {
        let rest = &suffix_sentence[pos..];
        let end = rest.find(['，', ',']).unwrap_or(rest.len());
        return truncate_condition_snippet(&rest[..end]);
    }
    let prefix_sent_lower = normalize_ascii_for_cue_match(prefix_sentence);
    if let Some(pos) = find_last_ascii_word(&prefix_sent_lower, "unless")
        && prefix_sentence.is_char_boundary(pos)
    {
        let rest = &prefix_sentence[pos..];
        let end = rest.find([',', '，']).unwrap_or(rest.len());
        return truncate_condition_snippet(&rest[..end]);
    }
    let suffix_sent_lower = normalize_ascii_for_cue_match(suffix_sentence);
    if let Some(pos) = find_last_ascii_word(&suffix_sent_lower, "unless")
        && suffix_sentence.is_char_boundary(pos)
    {
        let rest = &suffix_sentence[pos..];
        let end = rest.find([',', '，']).unwrap_or(rest.len());
        return truncate_condition_snippet(&rest[..end]);
    }

    let positive_cond = extract_positive_condition(prefix_sentence, prefix_clause);
    if !positive_cond.is_empty() {
        return positive_cond;
    }

    let trimmed_clause = truncate_condition_snippet(prefix_clause);
    if !trimmed_clause.is_empty() {
        return trimmed_clause;
    }
    truncate_condition_snippet(suffix_sentence)
}

fn infer_explicit_verb_relation(
    prefix_window: &str,
    prefix_window_lower: &str,
) -> Option<ExplicitVerbMatch> {
    if prefix_window.is_empty() {
        return None;
    }

    let mut best: Option<(usize, usize, ExplicitVerbMatch)> = None;
    let mut consider =
        |pos: usize, end: usize, rel: DependencyRelation, local_polarity: LocalVerbPolarity| {
            let len = end.saturating_sub(pos);
            let candidate_key = (end, len);
            if best.is_none_or(|(best_end, best_len, _)| candidate_key >= (best_end, best_len)) {
                best = Some((
                    end,
                    len,
                    ExplicitVerbMatch {
                        relation: rel,
                        local_polarity,
                    },
                ));
            }
        };

    for &verb in TRIGGERS_VERBS_CJK {
        if let Some(pos) = prefix_window.rfind(verb) {
            let pol = classify_tight_cjk_verb_negation(&prefix_window[..pos]);
            consider(pos, pos + verb.len(), DependencyRelation::Triggers, pol);
        }
    }
    for &verb in TRIGGERS_VERBS_EN {
        if let Some(pos) = find_last_ascii_word(prefix_window_lower, verb) {
            let pol = classify_tight_en_verb_negation(&prefix_window_lower[..pos]);
            consider(pos, pos + verb.len(), DependencyRelation::Triggers, pol);
        }
    }
    for &verb in REQUIRES_VERBS_CJK
        .iter()
        .chain(REQUIRES_VERBS_SEMANTIC_EXTRA_CJK.iter())
    {
        if let Some(pos) = prefix_window.rfind(verb) {
            let pol = classify_tight_cjk_verb_negation(&prefix_window[..pos]);
            consider(pos, pos + verb.len(), DependencyRelation::Requires, pol);
        }
    }
    for &verb in REQUIRES_VERBS_EN {
        if let Some(pos) = find_last_ascii_word(prefix_window_lower, verb) {
            let pol = classify_tight_en_verb_negation(&prefix_window_lower[..pos]);
            consider(pos, pos + verb.len(), DependencyRelation::Requires, pol);
        }
    }
    for &verb in SUPERSEDES_VERBS_CJK {
        let mut search_end = prefix_window.len();
        while let Some(pos) = prefix_window[..search_end].rfind(verb) {
            if !is_cjk_obsolescence_occurrence_negated(&prefix_window[..pos]) {
                consider(
                    pos,
                    pos + verb.len(),
                    DependencyRelation::Supersedes,
                    LocalVerbPolarity::Affirmative,
                );
                break;
            }
            if pos == 0 {
                break;
            }
            search_end = pos;
        }
    }
    for &verb in SUPERSEDES_VERBS_EN {
        let mut search_end = prefix_window_lower.len();
        while let Some(pos) = find_last_ascii_word(&prefix_window_lower[..search_end], verb) {
            if !is_en_obsolescence_occurrence_negated(&prefix_window_lower[..pos]) {
                consider(
                    pos,
                    pos + verb.len(),
                    DependencyRelation::Supersedes,
                    LocalVerbPolarity::Affirmative,
                );
                break;
            }
            if pos == 0 {
                break;
            }
            search_end = pos;
        }
    }
    for &verb in REFERENCES_VERBS_CJK {
        let mut search_end = prefix_window.len();
        while let Some(pos) = prefix_window[..search_end].rfind(verb) {
            let after_pos = pos + verb.len();
            if verb.chars().count() == 1
                && !cjk_single_verb_context_ok(
                    prefix_window,
                    pos,
                    verb,
                    &prefix_window[after_pos..],
                )
            {
                if pos == 0 {
                    break;
                }
                search_end = pos;
                continue;
            }
            let pol = classify_tight_cjk_verb_negation(&prefix_window[..pos]);
            consider(pos, after_pos, DependencyRelation::References, pol);
            break;
        }
    }
    for &verb in REFERENCES_VERBS_EN {
        if let Some(pos) = find_last_ascii_word(prefix_window_lower, verb) {
            let pol = classify_tight_en_verb_negation(&prefix_window_lower[..pos]);
            consider(pos, pos + verb.len(), DependencyRelation::References, pol);
        }
    }

    best.map(|(_, _, m)| m)
}

fn has_passive_agent_prefix(prefix_window: &str, prefix_window_lower: &str) -> bool {
    let trimmed = prefix_window.trim_end();
    if trimmed.ends_with(['被', '由', '受', '因'])
        || trimmed.ends_with("受到")
        || trimmed.ends_with("经由")
        || trimmed.ends_with("因为")
        || trimmed.ends_with("由于")
    {
        return true;
    }
    let trimmed_en = prefix_window_lower.trim_end();
    ["by", "from"].iter().any(|&prep| {
        trimmed_en.strip_suffix(prep).is_some_and(|before| {
            before.is_empty()
                || before
                    .as_bytes()
                    .last()
                    .is_some_and(|b| !b.is_ascii_alphanumeric())
        })
    })
}

fn find_causative_prefix_cjk(prefix_window: &str) -> Option<LocalVerbPolarity> {
    let mut best: Option<(usize, usize, LocalVerbPolarity)> = None;
    let mut consider = |pos: usize, end: usize| {
        let len = end.saturating_sub(pos);
        let key = (end, len);
        if best.is_none_or(|(best_end, best_len, _)| key >= (best_end, best_len)) {
            let pol = classify_tight_cjk_verb_negation(&prefix_window[..pos]);
            best = Some((end, len, pol));
        }
    };

    const MULTI_CAUSATIVE: &[&str] = &[
        "促使", "迫使", "逼迫", "致使", "致令", "催动", "驱动", "诱导",
    ];
    for &cue in MULTI_CAUSATIVE {
        if let Some(pos) = prefix_window.rfind(cue) {
            consider(pos, pos + cue.len());
        }
    }
    for (idx, ch) in prefix_window.char_indices() {
        let prev = prefix_window[..idx].chars().next_back();
        let end = idx + ch.len_utf8();
        let next = prefix_window[end..].chars().next();
        match ch {
            '令' => {
                let prev_noun = prev.is_some_and(|c| {
                    matches!(
                        c,
                        '命' | '法'
                            | '口'
                            | '军'
                            | '指'
                            | '律'
                            | '禁'
                            | '敕'
                            | '诏'
                            | '手'
                            | '腰'
                            | '铁'
                            | '银'
                            | '金'
                    )
                });
                let next_noun =
                    next.is_some_and(|c| matches!(c, '牌' | '箭' | '旗' | '符' | '状' | '文'));
                if !prev_noun && !next_noun {
                    consider(idx, end);
                }
            }
            '使' => {
                let prev_noun = prev.is_some_and(|c| {
                    matches!(
                        c,
                        '大' | '天' | '信' | '特' | '公' | '密' | '神' | '魔' | '差'
                    )
                });
                let next_noun = next.is_some_and(|c| {
                    matches!(
                        c,
                        '者' | '徒' | '团' | '节' | '馆' | '命' | '用' | '劲' | '力' | '唤'
                    )
                });
                if !prev_noun && !next_noun {
                    consider(idx, end);
                }
            }
            '让' => {
                let next_noun =
                    next.is_some_and(|c| matches!(c, '步' | '位' | '座' | '路' | '渡' | '贤'));
                if !next_noun {
                    consider(idx, end);
                }
            }
            _ => {}
        }
    }
    best.map(|(_, _, pol)| pol)
}

fn find_causative_prefix_en(prefix_window_lower: &str) -> Option<LocalVerbPolarity> {
    const EN_CAUSATIVES: &[&str] = &[
        "make", "makes", "made", "cause", "causes", "caused", "force", "forces", "forced", "let",
        "lets",
    ];
    let mut best: Option<(usize, usize, LocalVerbPolarity)> = None;
    for &cue in EN_CAUSATIVES {
        if let Some(pos) = find_last_ascii_word(prefix_window_lower, cue) {
            let end = pos + cue.len();
            let key = (end, cue.len());
            if best.is_none_or(|(best_end, best_len, _)| key >= (best_end, best_len)) {
                let pol = classify_tight_en_verb_negation(&prefix_window_lower[..pos]);
                best = Some((end, cue.len(), pol));
            }
        }
    }
    best.map(|(_, _, pol)| pol)
}

fn is_post_nominal_non_predicate_cjk_suffix(after_verb: &str) -> bool {
    let trimmed = after_verb.trim_start();
    trimmed.starts_with(['时', '前', '中', '期', '率', '者', '的', '之'])
        || [
            "条件", "方式", "机制", "流程", "规则", "章程", "说明", "状态", "期间", "之际", "之时",
            "概率", "记录", "传说", "历史",
        ]
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

fn is_post_nominal_intransitive_cjk_tail(after_verb: &str) -> bool {
    let mut rest = after_verb.trim_start();
    for particle in [
        "起来", "过来", "开来", "出来", "下去", "完毕", "成功", "了", "着",
    ] {
        if let Some(stripped) = rest.strip_prefix(particle) {
            rest = stripped.trim_start();
            break;
        }
    }
    rest.is_empty() || rest.starts_with(['于', '在', '至', '到', '向', '并', '且', '而'])
}

fn find_first_ascii_word(haystack_lower: &str, needle: &str) -> Option<usize> {
    let bytes = haystack_lower.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = haystack_lower[search_from..].find(needle) {
        let pos = search_from + rel;
        let before_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
        let after_idx = pos + needle.len();
        let after_ok = after_idx >= bytes.len() || !bytes[after_idx].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return Some(pos);
        }
        search_from = pos + 1;
    }
    None
}

fn infer_post_nominal_trigger_relation(
    prefix_window: &str,
    prefix_window_lower: &str,
    suffix_window: &str,
    suffix_self_window: &str,
) -> Option<ExplicitVerbMatch> {
    if suffix_self_window.is_empty() || has_passive_agent_prefix(prefix_window, prefix_window_lower)
    {
        return None;
    }

    // Clip before secondary punctuation or ASCII sentence period inside the same clause
    // (e.g. parenthetical markers like `苏醒（HOP2_ECLIPSE_RITUAL）` or `awakens.`).
    let suffix_bytes = suffix_self_window.as_bytes();
    let head_end = suffix_self_window
        .char_indices()
        .find_map(|(idx, ch)| {
            if matches!(
                ch,
                '、' | '：'
                    | ':'
                    | '（'
                    | '('
                    | '）'
                    | ')'
                    | '—'
                    | '–'
                    | '｜'
                    | '|'
                    | '「'
                    | '」'
                    | '『'
                    | '』'
                    | '【'
                    | '】'
                    | '《'
                    | '》'
                    | '"'
                    | '“'
                    | '”'
            ) {
                return Some(idx);
            }
            if ch == '.' {
                let next_idx = idx + 1;
                if next_idx >= suffix_bytes.len() || suffix_bytes[next_idx].is_ascii_whitespace() {
                    return Some(idx);
                }
            }
            None
        })
        .unwrap_or(suffix_self_window.len());
    let head_raw = suffix_self_window[..head_end].trim();
    if head_raw.is_empty() || head_raw.starts_with(['的', '之']) {
        return None;
    }

    let causative_cjk = find_causative_prefix_cjk(prefix_window);
    let cjk_head = slice_leading_chars(head_raw, POST_NOMINAL_HEAD_MAX_CJK_CHARS);
    let mut best_cjk: Option<(usize, &str)> = None;
    for &verb in POST_NOMINAL_TRIGGERS_VERBS_CJK {
        if let Some(pos) = cjk_head.find(verb)
            && best_cjk.is_none_or(|(best_pos, _)| pos < best_pos)
        {
            best_cjk = Some((pos, verb));
        }
    }

    if let Some((pos, verb)) = best_cjk {
        let before = cjk_head[..pos].trim();
        let verb_end = pos + verb.len();
        let after_in_head = &head_raw[verb_end..];
        let before_has_clause_break =
            before.chars().count() > 6 || before.contains(['而', '但', '却']);

        // Guard against temporal clauses like `赤月血脉苏醒后，...` when there is no causative
        // prefix (`令`/`使`/`让`), using the unclipped `suffix_window` before `后` was trimmed.
        let unclipped_after = suffix_window
            .strip_prefix(suffix_self_window)
            .unwrap_or("")
            .trim_start();
        let followed_by_temporal_after = after_in_head.trim().is_empty()
            && (unclipped_after.starts_with("之后")
                || unclipped_after.starts_with("以后")
                || unclipped_after.starts_with('后'));

        // Guard against transitive subject clauses clipped right before a bracketed direct object
        // (e.g. `【圣剑】不触发【血月仪式】`, where `【圣剑】` is the subject, not the target).
        let clipped_before_object = after_in_head.trim().is_empty()
            && suffix_self_window[head_end..]
                .trim_start()
                .starts_with(['【', '《', '「', '『', '[', '“', '"']);

        let intransitive_ok = POST_NOMINAL_INTRANSITIVE_TRIGGERS_CJK.contains(&verb)
            || causative_cjk.is_some()
            || (!clipped_before_object && is_post_nominal_intransitive_cjk_tail(after_in_head));

        if !before_has_clause_break
            && !is_post_nominal_non_predicate_cjk_suffix(after_in_head)
            && !(followed_by_temporal_after && causative_cjk.is_none())
            && intransitive_ok
        {
            let post_verb_polarity = if contains_any_cjk(before, DOUBLE_NEGATION_CUES_CJK) {
                LocalVerbPolarity::Uncertain
            } else {
                match classify_tight_cjk_verb_negation(before) {
                    LocalVerbPolarity::Affirmative
                        if contains_any_cjk(before, NEGATION_PREFIX_CUES_CJK) =>
                    {
                        LocalVerbPolarity::Negated
                    }
                    other => other,
                }
            };
            let local_polarity = combine_local_polarities(
                causative_cjk.unwrap_or(LocalVerbPolarity::Affirmative),
                post_verb_polarity,
            );
            return Some(ExplicitVerbMatch {
                relation: DependencyRelation::Triggers,
                local_polarity,
            });
        }
    }

    // English post-nominal trigger verbs (e.g. `Red Moon Bloodline awakens`,
    // `forces the Eclipse Ritual to activate`, `Awakening Check immediately triggers`).
    let en_head = slice_leading_chars(head_raw, POST_NOMINAL_HEAD_MAX_EN_CHARS);
    let en_head_lower = normalize_ascii_for_cue_match(en_head);
    let mut best_en: Option<(usize, &str)> = None;
    for &verb in POST_NOMINAL_TRIGGERS_VERBS_EN {
        if let Some(pos) = find_first_ascii_word(&en_head_lower, verb)
            && best_en.is_none_or(|(best_pos, _)| pos < best_pos)
        {
            best_en = Some((pos, verb));
        }
    }

    if let Some((pos, verb)) = best_en {
        let before = en_head_lower[..pos].trim();
        let before_words: Vec<&str> = before.split_whitespace().collect();
        let causative_en = find_causative_prefix_en(prefix_window_lower);
        let post_verb_polarity = match classify_tight_en_verb_negation(before) {
            LocalVerbPolarity::Affirmative
                if !ends_with_ascii_word(before, "not only")
                    && before_words.iter().any(|&w| {
                        matches!(
                            w,
                            "not"
                                | "never"
                                | "no"
                                | "cannot"
                                | "can't"
                                | "won't"
                                | "don't"
                                | "doesn't"
                                | "didn't"
                                | "without"
                        )
                    }) =>
            {
                LocalVerbPolarity::Negated
            }
            other => other,
        };
        let is_base_form = matches!(verb, "awaken" | "activate" | "trigger");
        let base_form_ok = !is_base_form
            || before_words.iter().any(|&w| {
                matches!(
                    w,
                    "to" | "will"
                        | "shall"
                        | "must"
                        | "do"
                        | "does"
                        | "did"
                        | "can"
                        | "cannot"
                        | "can't"
                        | "won't"
                        | "don't"
                        | "doesn't"
                        | "didn't"
                        | "wouldn't"
                        | "couldn't"
                )
            })
            || causative_en.is_some();

        let after = en_head_lower[pos + verb.len()..].trim();
        let after_ok = after.is_empty()
            || [
                "immediately",
                "instantly",
                "automatically",
                "within",
                "in ",
                "at ",
                "on ",
                "from ",
                "upon ",
                "and ",
            ]
            .iter()
            .any(|&prefix| after.starts_with(prefix));

        let max_before_words = if post_verb_polarity == LocalVerbPolarity::Affirmative {
            2
        } else {
            3
        };
        if before_words.len() <= max_before_words && base_form_ok && after_ok {
            let local_polarity = combine_local_polarities(
                causative_en.unwrap_or(LocalVerbPolarity::Affirmative),
                post_verb_polarity,
            );
            return Some(ExplicitVerbMatch {
                relation: DependencyRelation::Triggers,
                local_polarity,
            });
        }
    }

    None
}

/// Infers semantic relation, polarity, activation confidence, and optional activation condition
/// from both the preceding (`prefix`) and following (`suffix`) local clause around a mention.
pub fn infer_dependency_semantics(
    prefix: &str,
    suffix: &str,
    is_explicit_bracket_or_callout: bool,
) -> InferredDependencySemantics {
    let prefix_sentence = prefix
        .rsplit(is_sentence_break)
        .next()
        .unwrap_or(prefix)
        .trim_end();
    let prefix_clause = prefix
        .rsplit(is_clause_break)
        .next()
        .unwrap_or(prefix)
        .trim_end();
    let prefix_window = slice_trailing_chars(prefix_clause, SEMANTIC_WINDOW_CHARS);
    let prefix_window_lower = normalize_ascii_for_cue_match(prefix_window);

    let suffix_sentence = suffix
        .split(is_sentence_break)
        .next()
        .unwrap_or(suffix)
        .trim_start();
    let suffix_clause = suffix
        .split(is_clause_break)
        .next()
        .unwrap_or(suffix)
        .trim_start();
    let suffix_window = slice_leading_chars(suffix_clause, SEMANTIC_WINDOW_CHARS);
    let suffix_self_window = clip_suffix_for_self_status(suffix_window);
    let suffix_self_lower = normalize_ascii_for_cue_match(suffix_self_window);

    let explicit_verb_match = infer_explicit_verb_relation(prefix_window, &prefix_window_lower)
        .or_else(|| {
            infer_post_nominal_trigger_relation(
                prefix_window,
                &prefix_window_lower,
                suffix_window,
                suffix_self_window,
            )
        });
    let explicit_verb = explicit_verb_match.map(|m| m.relation);
    let local_verb_polarity = explicit_verb_match
        .map(|m| m.local_polarity)
        .unwrap_or(LocalVerbPolarity::Affirmative);
    let relation = explicit_verb.unwrap_or(DependencyRelation::References);

    // 1. Obsolescence / supersession cues in prefix or suffix of the same clause.
    if explicit_verb == Some(DependencyRelation::Supersedes)
        || contains_obsolescence_cue(prefix_window, &prefix_window_lower)
        || contains_obsolescence_cue(suffix_self_window, &suffix_self_lower)
    {
        return InferredDependencySemantics {
            relation: DependencyRelation::Supersedes,
            polarity: DependencyPolarity::DeprecatedOrSuperseded,
            activation_confidence: NEGATED_OR_DEPRECATED_ACTIVATION_CONFIDENCE,
            activation_condition: String::new(),
        };
    }

    // 2. Double-negation / exception / rhetorical-or-conditional verb negation guards route to
    //    Agent (`Uncertain`, 0.58).
    let prefix_sentence_lower = normalize_ascii_for_cue_match(prefix_sentence);
    let has_double_negation = contains_any_cjk(prefix_window, DOUBLE_NEGATION_CUES_CJK)
        || contains_any_ascii_cue(&prefix_window_lower, DOUBLE_NEGATION_CUES_EN);
    let suffix_clause_lower = normalize_ascii_for_cue_match(suffix_clause);
    let has_exception_after_comma = suffix_sentence
        .strip_prefix(suffix_clause)
        .map(|rest| {
            rest.trim_start_matches(|ch: char| ch.is_whitespace() || matches!(ch, '，' | ','))
        })
        .is_some_and(|after_comma| {
            after_comma.starts_with("除非") || {
                let lower = normalize_ascii_for_cue_match(after_comma);
                lower.starts_with("unless")
                    && lower
                        .as_bytes()
                        .get("unless".len())
                        .is_none_or(|b| !b.is_ascii_alphanumeric())
            }
        });
    let has_exception = contains_any_cjk(prefix_sentence, EXCEPTION_CUES_CJK)
        || contains_any_ascii_cue(&prefix_sentence_lower, EXCEPTION_CUES_EN)
        || contains_any_cjk(suffix_clause, EXCEPTION_CUES_CJK)
        || contains_any_ascii_cue(&suffix_clause_lower, EXCEPTION_CUES_EN)
        || has_exception_after_comma;

    if has_double_negation || has_exception || local_verb_polarity == LocalVerbPolarity::Uncertain {
        let condition =
            extract_uncertain_condition(prefix_sentence, prefix_clause, suffix_sentence);
        return InferredDependencySemantics {
            relation,
            polarity: DependencyPolarity::Uncertain,
            activation_confidence: UNCERTAIN_ACTIVATION_CONFIDENCE,
            activation_condition: condition,
        };
    }

    // 3. Clear single negation (tight verb-local or clause prefix/suffix negation).
    let has_prefix_negation = contains_cjk_prefix_negation(prefix_window)
        || contains_en_prefix_negation(&prefix_window_lower);
    let has_suffix_negation = contains_any_cjk(suffix_self_window, NEGATION_SUFFIX_CUES_CJK)
        || contains_any_ascii_cue(&suffix_self_lower, NEGATION_SUFFIX_CUES_EN);
    if local_verb_polarity == LocalVerbPolarity::Negated
        || has_prefix_negation
        || has_suffix_negation
    {
        return InferredDependencySemantics {
            relation,
            polarity: DependencyPolarity::Negated,
            activation_confidence: NEGATED_OR_DEPRECATED_ACTIVATION_CONFIDENCE,
            activation_condition: String::new(),
        };
    }

    // 4. Speculative / hypothetical / historical / narrative-hearsay modality.
    let has_speculative = contains_any_cjk(prefix_window, SPECULATIVE_CUES_CJK)
        || contains_any_ascii_cue(&prefix_window_lower, SPECULATIVE_CUES_EN)
        || contains_any_cjk(suffix_self_window, SPECULATIVE_CUES_CJK)
        || contains_any_ascii_cue(&suffix_self_lower, SPECULATIVE_CUES_EN);
    if has_speculative {
        let condition =
            extract_uncertain_condition(prefix_sentence, prefix_clause, suffix_sentence);
        return InferredDependencySemantics {
            relation,
            polarity: DependencyPolarity::Uncertain,
            activation_confidence: UNCERTAIN_ACTIVATION_CONFIDENCE,
            activation_condition: condition,
        };
    }

    // 5. Positive polarity calibration by operational strength and explicit callout framing.
    let activation_confidence = match explicit_verb {
        Some(DependencyRelation::Triggers | DependencyRelation::Requires) => {
            OPERATIONAL_TRIGGER_OR_REQUIRE_ACTIVATION_CONFIDENCE
        }
        Some(DependencyRelation::References) => OPERATIONAL_REFERENCE_ACTIVATION_CONFIDENCE,
        Some(DependencyRelation::Supersedes) => NEGATED_OR_DEPRECATED_ACTIVATION_CONFIDENCE,
        None if is_explicit_bracket_or_callout => BRACKET_CALLOUT_ACTIVATION_CONFIDENCE,
        None => BARE_PROSE_ACTIVATION_CONFIDENCE,
    };
    let activation_condition = extract_positive_condition(prefix_sentence, prefix_clause);

    InferredDependencySemantics {
        relation,
        polarity: DependencyPolarity::Positive,
        activation_confidence,
        activation_condition,
    }
}

fn find_last_ascii_word(haystack_lower: &str, needle: &str) -> Option<usize> {
    let bytes = haystack_lower.as_bytes();
    let mut search_end = haystack_lower.len();
    while let Some(pos) = haystack_lower[..search_end].rfind(needle) {
        let before_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
        let after_idx = pos + needle.len();
        let after_ok = after_idx >= bytes.len() || !bytes[after_idx].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return Some(pos);
        }
        if pos == 0 {
            break;
        }
        search_end = pos;
    }
    None
}

fn is_valid_mention_phrase(raw: &str, norm: &str, self_alias_norms: &HashSet<String>) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() || norm.is_empty() {
        return false;
    }
    if self_alias_norms.contains(norm) {
        return false;
    }
    if trimmed.contains('｜')
        || trimmed.contains('|')
        || trimmed.contains('=')
        || trimmed.contains("<%")
        || trimmed.contains("{{")
    {
        return false;
    }
    let cjk_count = norm.chars().filter(|&ch| is_cjk_char(ch)).count();
    let total_chars = norm.chars().count();
    if cjk_count > MAX_MENTION_CJK_CHARS || total_chars > MAX_MENTION_TOTAL_CHARS {
        return false;
    }
    if !meets_min_entity_length(norm) {
        return false;
    }
    if is_generic_everyday_term(trimmed) || is_generic_everyday_term(norm) {
        return false;
    }
    true
}

fn trim_concise_mention_phrase(raw_clause: &str) -> &str {
    let mut s = raw_clause.trim();

    // Strip optional leading Chinese aspect/auxiliary modifiers right after a verb.
    for prefix in [
        "相应的",
        "对应的",
        "相关的",
        "上述的",
        "上述",
        "一次",
        "一场",
        "一项",
        "一种",
        "一段",
        "照",
        "了",
        "着",
        "过",
        "出",
        "起",
        "到",
        "为",
        "成",
        "该",
        "此",
        "本",
        "其",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            let trimmed_rest = rest.trim_start();
            if !trimmed_rest.is_empty() {
                s = trimmed_rest;
                break;
            }
        }
    }

    // Strip leading English articles (byte-level ASCII check avoids slicing mid-UTF-8 char).
    for article in ["the ", "an ", "a "] {
        if s.len() > article.len()
            && s.as_bytes()[..article.len()].eq_ignore_ascii_case(article.as_bytes())
        {
            s = s[article.len()..].trim_start();
            break;
        }
    }

    // Cut at internal multi-character clause/suffix boundaries once we already have a meaningful stem.
    const INTERNAL_STOP_MARKERS: &[&str] = &[
        "的规则",
        "的条文",
        "的效果",
        "的检定",
        "的判定",
        "的流程",
        "的后果",
        "的时候",
        "不会触发",
        "不会生效",
        "不会启动",
        "无法启动",
        "不会引发",
        "不生效",
        "不适用",
        "已废止",
        "已废弃",
        "已作废",
        "已废除",
        "已失效",
        "已被取代",
        "被取代",
        "不再使用",
        "不再适用",
        "无效",
        "之后",
        "之前",
        "以后",
        "以前",
        "并且",
        "并将",
        "并使",
        "从而",
        "进而",
        "然后",
        "导致",
        "触发",
        "引起",
        "引发",
        "需要",
        "详见",
        "参见",
        "条文",
        "效果",
        "检定",
    ];
    let mut best_cut = s.len();
    for marker in INTERNAL_STOP_MARKERS {
        if let Some(pos) = s.find(marker) {
            let prefix = s[..pos].trim_end();
            let prefix_norm = normalize_entity_token(prefix);
            if meets_min_entity_length(&prefix_norm) && pos < best_cut {
                best_cut = pos;
            }
        }
    }
    s = s[..best_cut].trim();

    // Cut at English clause words.
    let s_lower = s.to_ascii_lowercase();
    let mut en_cut = s.len();
    for stop in [
        " which ",
        " that ",
        " when ",
        " after ",
        " before ",
        " and ",
        " or ",
        " then ",
        " to ",
        " for ",
        " in ",
        " on ",
        " with ",
        " from ",
        " by ",
        " as ",
        " immediately",
    ] {
        if let Some(pos) = s_lower.find(stop)
            && pos < en_cut
        {
            let prefix_norm = normalize_entity_token(&s[..pos]);
            if meets_min_entity_length(&prefix_norm) {
                en_cut = pos;
            }
        }
    }
    s = s[..en_cut].trim();

    // Cut at single-char CJK clause particles (`后`, `时`, `并`) once >= 2 non-space chars precede.
    let mut non_ws_chars = 0usize;
    let mut particle_cut = s.len();
    for (idx, ch) in s.char_indices() {
        if ch.is_whitespace() {
            continue;
        }
        if non_ws_chars >= 2 && matches!(ch, '后' | '时' | '并') {
            particle_cut = idx;
            break;
        }
        non_ws_chars += 1;
    }
    s = s[..particle_cut].trim();

    // Strip residual trailing particles/suffixes if a valid stem remains.
    loop {
        let before = s;
        for suffix in ["的规则", "条文", "效果", "检定", "后", "时", "并", "的"] {
            if let Some(stem) = s.strip_suffix(suffix) {
                let stem_trimmed = stem.trim_end();
                let stem_norm = normalize_entity_token(stem_trimmed);
                if meets_min_entity_length(&stem_norm) {
                    s = stem_trimmed;
                    break;
                }
            }
        }
        if s == before {
            break;
        }
    }

    strip_outer_brackets_and_quotes(s)
}

fn scan_raw_phrase_end(rest: &str) -> usize {
    let bytes = rest.as_bytes();
    for (idx, ch) in rest.char_indices() {
        if is_hard_clause_delimiter(ch) {
            return idx;
        }
        if ch == '.' {
            let next_idx = idx + 1;
            if next_idx >= bytes.len() || bytes[next_idx].is_ascii_whitespace() {
                return idx;
            }
        }
    }
    rest.len()
}

fn starts_with_any_clause_verb(text: &str) -> bool {
    let trimmed = text.trim_start();
    if trimmed.is_empty() {
        return false;
    }
    for &verb in TRIGGERS_VERBS_CJK
        .iter()
        .chain(REQUIRES_VERBS_CJK.iter())
        .chain(REFERENCES_VERBS_CJK.iter())
    {
        if verb.chars().count() >= 2 && trimmed.starts_with(verb) {
            return true;
        }
    }
    false
}

fn extract_bracketed_from_start(rest: &str) -> Option<(&str, usize)> {
    let open = rest.chars().next()?;
    let close = match open {
        '【' => '】',
        '《' => '》',
        '「' => '」',
        '『' => '』',
        '[' => ']',
        _ => return None,
    };
    let after_open = open.len_utf8();
    let rel_close = rest[after_open..].find(close)?;
    let inner = &rest[after_open..after_open + rel_close];
    let total_end = after_open + rel_close + close.len_utf8();
    Some((inner, total_end))
}

fn phrase_end_in_parent(parent: &str, sub: &str, fallback_end: usize) -> usize {
    let parent_start = parent.as_ptr() as usize;
    let parent_end = parent_start + parent.len();
    let sub_start = sub.as_ptr() as usize;
    let sub_end = sub_start + sub.len();
    if sub_start >= parent_start && sub_end <= parent_end {
        let rel = sub_end - parent_start;
        if parent.is_char_boundary(rel) {
            return rel;
        }
    }
    fallback_end.min(parent.len())
}

fn extract_post_verb_target_phrase(rest: &str) -> (&str, usize, usize, bool) {
    if let Some((inner, bracket_len)) = extract_bracketed_from_start(rest) {
        if rest.starts_with('[') {
            let after_bracket = &rest[bracket_len..];
            let trimmed_after = after_bracket.trim_start_matches([' ', '\t']);
            if trimmed_after.starts_with(':') || trimmed_after.starts_with('：') {
                let colon_ch = trimmed_after.chars().next().unwrap_or(':');
                let target_rel =
                    bracket_len + (after_bracket.len() - trimmed_after.len()) + colon_ch.len_utf8();
                let target_rest = &rest[target_rel..];
                let raw_end = scan_raw_phrase_end(target_rest);
                let phrase = trim_concise_mention_phrase(&target_rest[..raw_end]);
                let actual_end = target_rel + phrase_end_in_parent(target_rest, phrase, raw_end);
                return (phrase, actual_end, target_rel + raw_end, true);
            }
        }
        return (
            strip_outer_brackets_and_quotes(inner),
            bracket_len,
            bracket_len,
            true,
        );
    }
    let raw_end = scan_raw_phrase_end(rest);
    let phrase = trim_concise_mention_phrase(&rest[..raw_end]);
    let actual_end = phrase_end_in_parent(rest, phrase, raw_end);
    (phrase, actual_end, raw_end, false)
}

type MentionDedupKey = (String, String, DependencyRelation, DependencyPolarity);

fn extract_delimited_mentions_from_text(
    text: &str,
    unit_id: &str,
    self_alias_norms: &HashSet<String>,
    seen: &mut HashSet<MentionDedupKey>,
    out: &mut Vec<CandidateDependencyMention>,
) {
    let mut cursor = 0usize;
    while cursor < text.len() {
        let Some((rel_open, open_ch)) = text[cursor..]
            .char_indices()
            .find(|(_, ch)| matches!(ch, '【' | '《' | '「' | '『' | '['))
        else {
            break;
        };
        let open_pos = cursor + rel_open;
        let close_ch = match open_ch {
            '【' => '】',
            '《' => '》',
            '「' => '」',
            '『' => '』',
            '[' => ']',
            _ => unreachable!(),
        };
        let inner_start = open_pos + open_ch.len_utf8();
        let Some(rel_close) = text[inner_start..].find(close_ch) else {
            cursor = inner_start;
            continue;
        };
        let inner_end = inner_start + rel_close;
        let close_end = inner_end + close_ch.len_utf8();
        let inner = &text[inner_start..inner_end];

        // Exclude status-bar templates or multi-line blocks.
        if inner.contains('\n')
            || inner.contains('｜')
            || inner.contains('|')
            || inner.contains('=')
        {
            cursor = close_end;
            continue;
        }

        // Handle `[Cat]:Target` / `[Cat]：Target` syntax.
        let after_bracket = &text[close_end..];
        let trimmed_after = after_bracket.trim_start_matches([' ', '\t']);
        if open_ch == '[' && (trimmed_after.starts_with(':') || trimmed_after.starts_with('：')) {
            let colon_ch = trimmed_after.chars().next().unwrap_or(':');
            let colon_offset = close_end + (after_bracket.len() - trimmed_after.len());
            let target_start = colon_offset + colon_ch.len_utf8();
            let rest = &text[target_start..];
            let raw_end = scan_raw_phrase_end(rest);
            let phrase = trim_concise_mention_phrase(&rest[..raw_end]);
            let norm = normalize_entity_token(phrase);
            if is_valid_mention_phrase(phrase, &norm, self_alias_norms) {
                let actual_phrase_end = target_start + phrase_end_in_parent(rest, phrase, raw_end);
                let semantics =
                    infer_dependency_semantics(&text[..open_pos], &text[actual_phrase_end..], true);
                let dedup_key = (
                    unit_id.to_string(),
                    norm.clone(),
                    semantics.relation,
                    semantics.polarity,
                );
                if seen.insert(dedup_key) {
                    out.push(CandidateDependencyMention {
                        mention_raw: phrase.to_string(),
                        mention_norm: norm,
                        relation: semantics.relation,
                        polarity: semantics.polarity,
                        activation_confidence: semantics.activation_confidence,
                        activation_condition: semantics.activation_condition,
                        source_unit_id: unit_id.to_string(),
                        context_snippet: extract_context_snippet(
                            text,
                            open_pos,
                            target_start + raw_end,
                        ),
                    });
                }
            }
            cursor = target_start + raw_end;
            continue;
        }

        let cleaned = strip_outer_brackets_and_quotes(inner);
        let norm = normalize_entity_token(cleaned);
        if is_valid_mention_phrase(cleaned, &norm, self_alias_norms) {
            let semantics = infer_dependency_semantics(&text[..open_pos], &text[close_end..], true);
            let dedup_key = (
                unit_id.to_string(),
                norm.clone(),
                semantics.relation,
                semantics.polarity,
            );
            if seen.insert(dedup_key) {
                out.push(CandidateDependencyMention {
                    mention_raw: cleaned.to_string(),
                    mention_norm: norm,
                    relation: semantics.relation,
                    polarity: semantics.polarity,
                    activation_confidence: semantics.activation_confidence,
                    activation_condition: semantics.activation_condition,
                    source_unit_id: unit_id.to_string(),
                    context_snippet: extract_context_snippet(text, open_pos, close_end),
                });
            }
        }
        cursor = close_end;
    }
}

fn cjk_single_verb_context_ok(text: &str, pos: usize, verb: &str, after: &str) -> bool {
    let prev_char = text[..pos].chars().next_back();
    match verb {
        "见" => {
            // Avoid compound words like "看见", "听见", "遇见", "意见", "可见", "详见", "参见".
            prev_char.is_none_or(|ch| {
                ch.is_whitespace()
                    || is_hard_clause_delimiter(ch)
                    || matches!(ch, '请' | '可' | '另' | '亦' | '并')
            })
        }
        "按" => {
            let prev_ok = prev_char.is_none_or(|ch| {
                ch.is_whitespace()
                    || is_hard_clause_delimiter(ch)
                    || matches!(ch, '请' | '可' | '并' | '且' | '则' | '需' | '须' | '应')
            });
            let next_char = after.chars().next();
            let next_ok = next_char
                .is_none_or(|ch| !matches!(ch, '下' | '住' | '压' | '键' | '钮' | '摩' | '着'));
            prev_ok && next_ok
        }
        _ => true,
    }
}

fn starts_with_post_verb_non_target_cjk(rest: &str) -> bool {
    let trimmed = rest.trim_start();
    trimmed.starts_with(['时', '后', '前', '中', '期', '率', '者', '的', '之'])
        || [
            "条件", "方式", "机制", "效果", "流程", "规则", "章程", "说明", "状态", "期间", "之际",
            "之时",
        ]
        .iter()
        .any(|prefix| trimmed.starts_with(prefix))
}

fn extract_post_verb_mentions_from_text(
    text: &str,
    unit_id: &str,
    self_alias_norms: &HashSet<String>,
    seen: &mut HashSet<MentionDedupKey>,
    out: &mut Vec<CandidateDependencyMention>,
) {
    // Skip post-verb scanning when the entire text (e.g. a unit's own title like "秘术启动章程")
    // is already a self-alias, preventing verb substrings inside entity names from emitting noise.
    if self_alias_norms.contains(&normalize_entity_token(text)) {
        return;
    }

    let cjk_verbs: &[&[&str]] = &[TRIGGERS_VERBS_CJK, REQUIRES_VERBS_CJK, REFERENCES_VERBS_CJK];

    for &verbs in cjk_verbs {
        for &verb in verbs {
            let mut search_from = 0usize;
            while let Some(rel_pos) = text[search_from..].find(verb) {
                let verb_pos = search_from + rel_pos;
                let after_verb = verb_pos + verb.len();
                search_from = after_verb;

                // Skip shorter suffix matches inside longer CJK verbs (e.g. "进行" inside "必须进行").
                if verb == "进行"
                    && (text[..verb_pos].ends_with("必须") || text[..verb_pos].ends_with('须'))
                {
                    continue;
                }
                if verb.chars().count() == 1
                    && !cjk_single_verb_context_ok(text, verb_pos, verb, &text[after_verb..])
                {
                    continue;
                }

                let rest_raw = &text[after_verb..];
                let ws_skip = rest_raw.len() - rest_raw.trim_start_matches([' ', '\t']).len();
                let phrase_start = after_verb + ws_skip;
                let rest = &text[phrase_start..];
                if rest.is_empty()
                    || starts_with_any_clause_verb(rest)
                    || starts_with_post_verb_non_target_cjk(rest)
                {
                    continue;
                }

                let (phrase, actual_rel_end, context_rel_end, is_bracketed) =
                    extract_post_verb_target_phrase(rest);
                let actual_phrase_end = phrase_start + actual_rel_end;
                let context_phrase_end = phrase_start + context_rel_end;

                let norm = normalize_entity_token(phrase);
                if !is_valid_mention_phrase(phrase, &norm, self_alias_norms) {
                    continue;
                }
                let semantics = infer_dependency_semantics(
                    &text[..phrase_start],
                    &text[actual_phrase_end..],
                    is_bracketed,
                );
                let dedup_key = (
                    unit_id.to_string(),
                    norm.clone(),
                    semantics.relation,
                    semantics.polarity,
                );
                if seen.insert(dedup_key) {
                    out.push(CandidateDependencyMention {
                        mention_raw: phrase.to_string(),
                        mention_norm: norm,
                        relation: semantics.relation,
                        polarity: semantics.polarity,
                        activation_confidence: semantics.activation_confidence,
                        activation_condition: semantics.activation_condition,
                        source_unit_id: unit_id.to_string(),
                        context_snippet: extract_context_snippet(
                            text,
                            verb_pos,
                            context_phrase_end,
                        ),
                    });
                }
            }
        }
    }

    // English post-verb causal/reference patterns (case-insensitive with ASCII word boundaries).
    let text_lower = text.to_ascii_lowercase();
    let en_verbs: &[&[&str]] = &[TRIGGERS_VERBS_EN, REQUIRES_VERBS_EN, REFERENCES_VERBS_EN];

    for &verbs in en_verbs {
        for &verb in verbs {
            let mut search_from = 0usize;
            while let Some(rel_pos) = text_lower[search_from..].find(verb) {
                let verb_pos = search_from + rel_pos;
                let after_verb = verb_pos + verb.len();
                search_from = after_verb;

                let bytes = text_lower.as_bytes();
                let before_ok = verb_pos == 0 || !bytes[verb_pos - 1].is_ascii_alphanumeric();
                let after_ok = after_verb < bytes.len()
                    && (bytes[after_verb].is_ascii_whitespace()
                        || matches!(bytes[after_verb], b':' | b'[' | b'"' | b'\''));
                if !before_ok || !after_ok {
                    continue;
                }

                // Avoid slicing non-char boundaries in original UTF-8 text when ASCII lowercased
                // length matches (guaranteed for ASCII verbs, guarded defensively anyway).
                if !text.is_char_boundary(verb_pos) || !text.is_char_boundary(after_verb) {
                    continue;
                }

                let rest_raw = &text[after_verb..];
                let ws_skip = rest_raw.len() - rest_raw.trim_start_matches([' ', '\t', ':']).len();
                let phrase_start = after_verb + ws_skip;
                let rest = &text[phrase_start..];
                if rest.is_empty() {
                    continue;
                }

                let (phrase, actual_rel_end, context_rel_end, is_bracketed) =
                    extract_post_verb_target_phrase(rest);
                let actual_phrase_end = phrase_start + actual_rel_end;
                let context_phrase_end = phrase_start + context_rel_end;

                let norm = normalize_entity_token(phrase);
                if !is_valid_mention_phrase(phrase, &norm, self_alias_norms) {
                    continue;
                }
                let semantics = infer_dependency_semantics(
                    &text[..phrase_start],
                    &text[actual_phrase_end..],
                    is_bracketed,
                );
                let dedup_key = (
                    unit_id.to_string(),
                    norm.clone(),
                    semantics.relation,
                    semantics.polarity,
                );
                if seen.insert(dedup_key) {
                    out.push(CandidateDependencyMention {
                        mention_raw: phrase.to_string(),
                        mention_norm: norm,
                        relation: semantics.relation,
                        polarity: semantics.polarity,
                        activation_confidence: semantics.activation_confidence,
                        activation_condition: semantics.activation_condition,
                        source_unit_id: unit_id.to_string(),
                        context_snippet: extract_context_snippet(
                            text,
                            verb_pos,
                            context_phrase_end,
                        ),
                    });
                }
            }
        }
    }
}

/// Scans compiled units' `title` and `compact_text` for delimited references (`【...】`, `《...》`,
/// `「...」`, `『...』`, `[...]`, `[Cat]:Target`) and unbracketed post-verb causal/requirement/
/// reference noun phrases.
///
/// Deduplicates results by `(source_unit_id, mention_norm, relation, polarity)` and skips
/// self-mentions present in `self_alias_norms`.
pub fn extract_candidate_dependency_mentions(
    units: &[CompiledUnit],
    self_alias_norms: &HashSet<String>,
) -> Vec<CandidateDependencyMention> {
    let mut seen = HashSet::<MentionDedupKey>::new();
    let mut mentions = Vec::new();

    for unit in units {
        for text in [&unit.title, &unit.compact_text] {
            if text.trim().is_empty() {
                continue;
            }
            extract_delimited_mentions_from_text(
                text,
                &unit.unit_id,
                self_alias_norms,
                &mut seen,
                &mut mentions,
            );
            extract_post_verb_mentions_from_text(
                text,
                &unit.unit_id,
                self_alias_norms,
                &mut seen,
                &mut mentions,
            );
        }
    }

    mentions
}

fn lcs_length(a: &[char], b: &[char]) -> usize {
    if a.is_empty() || b.is_empty() {
        return 0;
    }
    let mut prev = vec![0usize; b.len() + 1];
    let mut curr = vec![0usize; b.len() + 1];
    for &ca in a {
        for (j, &cb) in b.iter().enumerate() {
            curr[j + 1] = if ca == cb {
                prev[j] + 1
            } else {
                prev[j + 1].max(curr[j])
            };
        }
        std::mem::swap(&mut prev, &mut curr);
        curr.fill(0);
    }
    prev[b.len()]
}

fn dice_bigram_similarity(a: &[char], b: &[char]) -> f32 {
    if a.len() < 2 || b.len() < 2 {
        return 0.0;
    }
    let mut counts_a = HashMap::<(char, char), usize>::new();
    for pair in a.windows(2) {
        *counts_a.entry((pair[0], pair[1])).or_insert(0) += 1;
    }
    let mut intersection = 0usize;
    for pair in b.windows(2) {
        if let Some(cnt) = counts_a.get_mut(&(pair[0], pair[1]))
            && *cnt > 0
        {
            *cnt -= 1;
            intersection += 1;
        }
    }
    let total = (a.len() - 1) + (b.len() - 1);
    if total == 0 {
        0.0
    } else {
        (2 * intersection) as f32 / total as f32
    }
}

/// Computes deterministic similarity in `[0.0, 1.0]` between two CJK entity tokens using
/// classical-particle stripping, shared leading CJK root verification (`>= 2`), ordered
/// character subsequence F1 (LCS), and Dice bigram overlap.
///
/// Zero hardcoded domain words are used. Unrelated paraphrases or tokens with distinct leading
/// roots return `0.0` so compile-time vector linking handles true semantic paraphrases.
pub fn cjk_variant_similarity(a: &str, b: &str) -> f32 {
    let norm_a = normalize_entity_token(a);
    let norm_b = normalize_entity_token(b);
    if norm_a.is_empty() || norm_b.is_empty() {
        return 0.0;
    }
    if norm_a == norm_b {
        return 1.0;
    }

    let stem_a = strip_classical_particles(&norm_a);
    let stem_b = strip_classical_particles(&norm_b);
    let cjk_a: Vec<char> = stem_a.chars().filter(|&ch| is_cjk_char(ch)).collect();
    let cjk_b: Vec<char> = stem_b.chars().filter(|&ch| is_cjk_char(ch)).collect();
    if cjk_a.len() < 2 || cjk_b.len() < 2 {
        return 0.0;
    }

    let common_leading_cjk = cjk_a
        .iter()
        .zip(cjk_b.iter())
        .take_while(|(ca, cb)| ca == cb)
        .count();
    if common_leading_cjk < 2 {
        return 0.0;
    }

    if stem_a == stem_b {
        return 0.94;
    }

    let chars_a: Vec<char> = stem_a.chars().collect();
    let chars_b: Vec<char> = stem_b.chars().collect();
    let lcs = lcs_length(&chars_a, &chars_b);
    let lcs_f1 = (2 * lcs) as f32 / (chars_a.len() + chars_b.len()) as f32;
    let dice = dice_bigram_similarity(&chars_a, &chars_b);
    (0.5 * lcs_f1 + 0.5 * dice).clamp(0.0, 1.0)
}

fn resolution_source_rank(src: EdgeResolutionSource) -> u8 {
    match src {
        EdgeResolutionSource::ExactAlias => 5,
        EdgeResolutionSource::NormalizedAlias => 4,
        EdgeResolutionSource::FuzzyAlias => 3,
        EdgeResolutionSource::LlmCompiled => 2,
        EdgeResolutionSource::SemanticVector => 1,
    }
}

fn relation_rank(rel: DependencyRelation) -> u8 {
    match rel {
        DependencyRelation::Triggers => 4,
        DependencyRelation::Requires => 3,
        DependencyRelation::Supersedes => 2,
        DependencyRelation::References => 1,
    }
}

fn edge_semantic_tier(edge: &CompiledDependencyEdge) -> u8 {
    if edge.polarity == DependencyPolarity::Positive
        && !edge.is_suppressed_in_closure()
        && edge.activation_confidence >= OPERATIONAL_REFERENCE_ACTIVATION_CONFIDENCE - 1e-4
    {
        4
    } else if edge.is_suppressed_in_closure() {
        3
    } else if edge.polarity == DependencyPolarity::Positive
        && edge.activation_confidence >= DEPENDENCY_CLOSURE_HIGH_CONFIDENCE
    {
        2
    } else {
        1
    }
}

fn should_replace_edge(
    existing: &CompiledDependencyEdge,
    candidate: &CompiledDependencyEdge,
) -> bool {
    let existing_tier = edge_semantic_tier(existing);
    let candidate_tier = edge_semantic_tier(candidate);
    if candidate_tier != existing_tier {
        return candidate_tier > existing_tier;
    }
    if (candidate.confidence - existing.confidence).abs() > 1e-5 {
        return candidate.confidence > existing.confidence;
    }
    if (candidate.activation_confidence - existing.activation_confidence).abs() > 1e-5 {
        return candidate.activation_confidence > existing.activation_confidence;
    }
    let cand_rel = relation_rank(candidate.relation);
    let exist_rel = relation_rank(existing.relation);
    if cand_rel != exist_rel {
        return cand_rel > exist_rel;
    }
    resolution_source_rank(candidate.resolution_source)
        > resolution_source_rank(existing.resolution_source)
}

#[derive(Debug, Clone, Default)]
struct EntryAliasTarget {
    entry_level_raws: Vec<String>,
    unit_raws: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Default)]
struct EntrySelfAliases {
    entry_level: HashSet<String>,
    by_unit: HashMap<String, HashSet<String>>,
}

impl EntrySelfAliases {
    fn insert(&mut self, unit_id: &str, alias_norm: String) {
        if unit_id.is_empty() {
            self.entry_level.insert(alias_norm);
        } else {
            self.by_unit
                .entry(unit_id.to_string())
                .or_default()
                .insert(alias_norm);
        }
    }

    fn is_empty(&self) -> bool {
        self.entry_level.is_empty() && self.by_unit.is_empty()
    }

    fn for_unit(&self, unit_id: &str) -> HashSet<String> {
        let mut out = self.by_unit.get(unit_id).cloned().unwrap_or_default();
        for norm in &self.entry_level {
            let claimed_by_other_unit = self
                .by_unit
                .iter()
                .any(|(other_uid, set)| other_uid != unit_id && set.contains(norm));
            if !claimed_by_other_unit {
                out.insert(norm.clone());
            }
        }
        out
    }
}

struct ResolvedTargetCandidate<'a> {
    target_book: &'a str,
    target_uid: i64,
    target_unit_id: String,
    ambiguous_within_entry: bool,
    raws: Vec<&'a str>,
}

fn resolve_exact_targets_for_source<'a>(
    source_book: &str,
    source_uid: i64,
    source_unit_id: &str,
    target_map: &'a BTreeMap<(String, i64), EntryAliasTarget>,
) -> Vec<ResolvedTargetCandidate<'a>> {
    let mut candidates = Vec::new();
    for ((t_book, t_uid), target) in target_map {
        let is_same_entry = t_book == source_book && *t_uid == source_uid;
        if is_same_entry {
            // Allow intra-entry cross-unit edges ONLY when both source and target have distinct
            // non-empty unit_ids; always reject self-loops (`u -> u` or `u -> ""`).
            if source_unit_id.is_empty() {
                continue;
            }
            let other_units: Vec<(&String, &Vec<String>)> = target
                .unit_raws
                .iter()
                .filter(|(u_id, _)| u_id.as_str() != source_unit_id)
                .collect();
            if other_units.is_empty() {
                continue;
            }
            let ambiguous_sibling = other_units.len() > 1;
            for (u_id, u_raws) in other_units {
                candidates.push(ResolvedTargetCandidate {
                    target_book: t_book.as_str(),
                    target_uid: *t_uid,
                    target_unit_id: u_id.clone(),
                    ambiguous_within_entry: ambiguous_sibling,
                    raws: u_raws.iter().map(String::as_str).collect(),
                });
            }
        } else {
            match target.unit_raws.len() {
                0 => {
                    candidates.push(ResolvedTargetCandidate {
                        target_book: t_book.as_str(),
                        target_uid: *t_uid,
                        target_unit_id: String::new(),
                        ambiguous_within_entry: false,
                        raws: target.entry_level_raws.iter().map(String::as_str).collect(),
                    });
                }
                1 => {
                    let (u_id, u_raws) = target.unit_raws.iter().next().expect("len == 1");
                    let mut raws: Vec<&str> = u_raws.iter().map(String::as_str).collect();
                    for r in &target.entry_level_raws {
                        if !raws.contains(&r.as_str()) {
                            raws.push(r.as_str());
                        }
                    }
                    candidates.push(ResolvedTargetCandidate {
                        target_book: t_book.as_str(),
                        target_uid: *t_uid,
                        target_unit_id: u_id.clone(),
                        ambiguous_within_entry: false,
                        raws,
                    });
                }
                _ => {
                    let mut raws: Vec<&str> =
                        target.entry_level_raws.iter().map(String::as_str).collect();
                    for u_raws in target.unit_raws.values() {
                        for r in u_raws {
                            if !raws.contains(&r.as_str()) {
                                raws.push(r.as_str());
                            }
                        }
                    }
                    candidates.push(ResolvedTargetCandidate {
                        target_book: t_book.as_str(),
                        target_uid: *t_uid,
                        target_unit_id: String::new(),
                        ambiguous_within_entry: true,
                        raws,
                    });
                }
            }
        }
    }

    // Lexical-scope precedence (like a real compiler): prefer same-book definitions over
    // cross-book homonyms so unrelated books never degrade unique same-book links to 0.60.
    if candidates.iter().any(|c| c.target_book == source_book) {
        candidates.retain(|c| c.target_book == source_book);
    }
    candidates
}

fn normalize_for_direct_scan(text: &str) -> (String, String, Vec<(usize, usize)>) {
    let without_acu = strip_acu_meta_comment(text);
    let cleaned = policy_directive_regex()
        .replace_all(&without_acu, " ")
        .into_owned();
    let mut norm = String::with_capacity(cleaned.len());
    let mut char_spans = Vec::<(usize, usize)>::with_capacity(cleaned.len());
    for (byte_idx, ch) in cleaned.char_indices() {
        let mapped = to_halfwidth_ascii(ch);
        if mapped.is_whitespace()
            || matches!(mapped, '\u{200B}' | '\u{FEFF}')
            || is_removable_bracket_or_quote(mapped)
        {
            continue;
        }
        let lower = mapped.to_ascii_lowercase();
        let byte_end = byte_idx + ch.len_utf8();
        norm.push(lower);
        char_spans.push((byte_idx, byte_end));
    }
    (cleaned, norm, char_spans)
}

fn expand_enclosing_callout_brackets(
    text: &str,
    byte_start: usize,
    byte_end: usize,
) -> (usize, usize, bool) {
    let before = &text[..byte_start];
    let after = &text[byte_end..];
    let before_trimmed = before.trim_end_matches([' ', '\t']);
    let after_trimmed = after.trim_start_matches([' ', '\t']);
    if let (Some(open), Some(close)) = (
        before_trimmed.chars().next_back(),
        after_trimmed.chars().next(),
    ) {
        let is_pair = matches!(
            (open, close),
            ('【', '】') | ('《', '》') | ('「', '」') | ('『', '』') | ('[', ']')
        );
        if is_pair {
            let new_start = before_trimmed.len() - open.len_utf8();
            let after_ws = after.len() - after_trimmed.len();
            let new_end = byte_end + after_ws + close.len_utf8();
            return (new_start, new_end, true);
        }
    }
    (byte_start, byte_end, false)
}

struct CorpusAliasEntry {
    alias_norm: String,
    alias_char_len: usize,
    first_is_ascii_alnum: bool,
    last_is_ascii_alnum: bool,
    targets: BTreeMap<(String, i64), EntryAliasTarget>,
}

struct DirectScanMatch {
    corpus_idx: usize,
    byte_start: usize,
    byte_end: usize,
}

struct DirectScanIndex {
    entries: Vec<CorpusAliasEntry>,
    prefix_buckets: HashMap<(char, char), Vec<usize>>,
}

impl DirectScanIndex {
    fn build(exact_index: &HashMap<String, BTreeMap<(String, i64), EntryAliasTarget>>) -> Self {
        let mut entries = Vec::new();
        let mut prefix_buckets = HashMap::<(char, char), Vec<usize>>::new();

        for (alias_norm, targets) in exact_index {
            if !meets_min_entity_length(alias_norm) || is_generic_everyday_term(alias_norm) {
                continue;
            }
            let alias_char_len = alias_norm.chars().count();
            if alias_char_len < 2 {
                continue;
            }
            let mut chars = alias_norm.chars();
            let (Some(c0), Some(c1)) = (chars.next(), chars.next()) else {
                continue;
            };
            let first_is_ascii_alnum = c0.is_ascii_alphanumeric();
            let last_is_ascii_alnum = alias_norm
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric());

            let idx = entries.len();
            entries.push(CorpusAliasEntry {
                alias_norm: alias_norm.clone(),
                alias_char_len,
                first_is_ascii_alnum,
                last_is_ascii_alnum,
                targets: targets.clone(),
            });
            prefix_buckets.entry((c0, c1)).or_default().push(idx);
        }

        Self {
            entries,
            prefix_buckets,
        }
    }

    fn scan_unit_text(
        &self,
        cleaned_text: &str,
        unit_norm: &str,
        char_spans: &[(usize, usize)],
    ) -> Vec<DirectScanMatch> {
        let mut matches = Vec::new();
        let norm_chars: Vec<(usize, char)> = unit_norm.char_indices().collect();
        if norm_chars.len() < 2 {
            return matches;
        }

        let cleaned_bytes = cleaned_text.as_bytes();
        for pos in 0..norm_chars.len().saturating_sub(1) {
            let key = (norm_chars[pos].1, norm_chars[pos + 1].1);
            let Some(bucket) = self.prefix_buckets.get(&key) else {
                continue;
            };
            let slice = &unit_norm[norm_chars[pos].0..];
            for &idx in bucket {
                let entry = &self.entries[idx];
                if !slice.starts_with(&entry.alias_norm) {
                    continue;
                }
                let end_char_pos = pos + entry.alias_char_len - 1;
                if end_char_pos >= char_spans.len() {
                    continue;
                }
                let byte_start = char_spans[pos].0;
                let byte_end = char_spans[end_char_pos].1;

                // Never match across clause/line boundaries in the original text.
                let raw_span = &cleaned_text[byte_start..byte_end];
                if raw_span.chars().any(is_clause_break) {
                    continue;
                }
                if entry.first_is_ascii_alnum
                    && byte_start > 0
                    && cleaned_bytes[byte_start - 1].is_ascii_alphanumeric()
                {
                    continue;
                }
                if entry.last_is_ascii_alnum
                    && byte_end < cleaned_bytes.len()
                    && cleaned_bytes[byte_end].is_ascii_alphanumeric()
                {
                    continue;
                }

                matches.push(DirectScanMatch {
                    corpus_idx: idx,
                    byte_start,
                    byte_end,
                });
            }
        }

        matches
    }
}

/// Resolves semantic dependency edges deterministically across `book_entries` using `all_aliases`,
/// returning `(resolved_edges, unresolved_mentions)`.
///
/// Resolution tiers:
/// 1. Exact/Normalized alias match (`ExactAlias` / `NormalizedAlias`, `0.96` unique, `0.60` ambiguous),
///    applied to extracted mentions AND direct unbracketed unit-text scanning with full prefix +
///    suffix polarity/obsolescence/activation-confidence inference and unit-to-unit targeting.
/// 2. Fuzzy classical/stylized CJK variant match (`FuzzyAlias`, score >= `0.74` with top-1 vs top-2
///    margin >= `0.08`, confidence `(score * 0.92).min(0.86)`).
/// 3. Remaining unresolved mentions are returned in `unresolved_mentions` for compile-time dense
///    vector semantic linking or LLM linking.
#[allow(clippy::type_complexity)]
pub fn resolve_dependency_edges_locally(
    book_entries: &[(&WorldEntry, &[CompiledUnit])],
    all_aliases: &[CompiledEntityAlias],
) -> (
    Vec<CompiledDependencyEdge>,
    Vec<(String, i64, CandidateDependencyMention)>,
) {
    let mut self_aliases_by_entry = HashMap::<(String, i64), EntrySelfAliases>::new();
    let mut exact_index = HashMap::<String, BTreeMap<(String, i64), EntryAliasTarget>>::new();
    let mut fuzzy_targets_map = BTreeMap::<(String, i64), Vec<(String, String)>>::new();

    for alias in all_aliases {
        if alias.book_name.is_empty() || alias.alias_norm.is_empty() {
            continue;
        }
        let target_key = (alias.book_name.clone(), alias.uid);
        let unit_id = alias.unit_id.trim();
        self_aliases_by_entry
            .entry(target_key.clone())
            .or_default()
            .insert(unit_id, alias.alias_norm.clone());

        let entry_target = exact_index
            .entry(alias.alias_norm.clone())
            .or_default()
            .entry(target_key.clone())
            .or_default();
        if unit_id.is_empty() {
            if !entry_target.entry_level_raws.contains(&alias.alias_raw) {
                entry_target.entry_level_raws.push(alias.alias_raw.clone());
            }
        } else {
            let unit_raws = entry_target
                .unit_raws
                .entry(unit_id.to_string())
                .or_default();
            if !unit_raws.contains(&alias.alias_raw) {
                unit_raws.push(alias.alias_raw.clone());
            }
        }

        if alias.alias_norm.chars().filter(|&c| is_cjk_char(c)).count() >= 2 {
            let norm_list = fuzzy_targets_map.entry(target_key).or_default();
            let pair = (unit_id.to_string(), alias.alias_norm.clone());
            if !norm_list.contains(&pair) {
                norm_list.push(pair);
            }
        }
    }

    // Ensure every source entry's own aliases are always present in `self_aliases_by_entry` so
    // self-referential loops are never emitted even when `all_aliases` is partial.
    for &(entry, units) in book_entries {
        let entry_key = (entry.book_name.clone(), entry.uid);
        let self_entry = self_aliases_by_entry.entry(entry_key).or_default();
        if self_entry.is_empty() {
            let (_, extracted) = extract_entry_entity_aliases(entry, units);
            for alias in extracted {
                self_entry.insert(alias.unit_id.trim(), alias.alias_norm);
            }
        }
    }

    let fuzzy_targets: Vec<((String, i64), Vec<(String, String)>)> =
        fuzzy_targets_map.into_iter().collect();
    let direct_scan_index = DirectScanIndex::build(&exact_index);

    type EdgeDedupKey = (String, i64, String, String, i64, String);
    let mut edge_map = HashMap::<EdgeDedupKey, CompiledDependencyEdge>::new();
    let mut unresolved_mentions = Vec::<(String, i64, CandidateDependencyMention)>::new();

    fn record_edge(
        edge_map: &mut HashMap<EdgeDedupKey, CompiledDependencyEdge>,
        edge: CompiledDependencyEdge,
    ) {
        // Strict self-loop guard: intra-entry edges are allowed ONLY between distinct non-empty
        // unit IDs; self-unit loops and same-entry entry-level loops are always rejected.
        if edge.source_book == edge.target_book
            && edge.source_uid == edge.target_uid
            && (edge.source_unit_id.is_empty()
                || edge.target_unit_id.is_empty()
                || edge.source_unit_id == edge.target_unit_id)
        {
            return;
        }
        let key = (
            edge.source_book.clone(),
            edge.source_uid,
            edge.source_unit_id.clone(),
            edge.target_book.clone(),
            edge.target_uid,
            edge.target_unit_id.clone(),
        );
        edge_map
            .entry(key)
            .and_modify(|existing| {
                if should_replace_edge(existing, &edge) {
                    *existing = edge.clone();
                }
            })
            .or_insert(edge);
    }

    for &(entry, units) in book_entries {
        if units.is_empty() {
            continue;
        }
        let source_key = (entry.book_name.clone(), entry.uid);
        let entry_self_aliases = self_aliases_by_entry
            .get(&source_key)
            .cloned()
            .unwrap_or_default();

        for unit in units {
            let unit_self_aliases = entry_self_aliases.for_unit(&unit.unit_id);

            // Phase 1 & 2: Resolve structured & post-verb candidate mentions for this unit.
            let mentions = extract_candidate_dependency_mentions(
                std::slice::from_ref(unit),
                &unit_self_aliases,
            );
            for mention in mentions {
                // Tier 1: Exact / Normalized alias lookup (same-book lexical scope first,
                // unit-to-unit resolution when a target unit uniquely claims the alias).
                if let Some(target_map) = exact_index.get(&mention.mention_norm) {
                    let candidates = resolve_exact_targets_for_source(
                        &entry.book_name,
                        entry.uid,
                        &mention.source_unit_id,
                        target_map,
                    );

                    if !candidates.is_empty() {
                        let is_unique =
                            candidates.len() == 1 && !candidates[0].ambiguous_within_entry;
                        let confidence = if is_unique {
                            EXACT_UNIQUE_EDGE_CONFIDENCE
                        } else {
                            EXACT_AMBIGUOUS_EDGE_CONFIDENCE
                        };
                        let mention_raw_clean =
                            strip_outer_brackets_and_quotes(&mention.mention_raw);
                        for candidate in candidates {
                            let raw_matched = candidate
                                .raws
                                .iter()
                                .any(|r| strip_outer_brackets_and_quotes(r) == mention_raw_clean);
                            let resolution_source = if raw_matched {
                                EdgeResolutionSource::ExactAlias
                            } else {
                                EdgeResolutionSource::NormalizedAlias
                            };
                            record_edge(
                                &mut edge_map,
                                CompiledDependencyEdge {
                                    source_book: entry.book_name.clone(),
                                    source_uid: entry.uid,
                                    source_unit_id: mention.source_unit_id.clone(),
                                    target_book: candidate.target_book.to_string(),
                                    target_uid: candidate.target_uid,
                                    target_unit_id: candidate.target_unit_id,
                                    relation: mention.relation,
                                    polarity: mention.polarity,
                                    confidence,
                                    activation_confidence: mention.activation_confidence,
                                    activation_condition: mention.activation_condition.clone(),
                                    resolution_source,
                                    matched_mention: mention.mention_raw.clone(),
                                },
                            );
                        }
                        continue;
                    }
                }

                // Tier 2: Fuzzy CJK variant matching (same-book scope first, then cross-book
                // fallback, requiring unambiguous top-1 with clear margin over top-2).
                let find_fuzzy_winner =
                    |same_book_only: bool| -> Option<(&(String, i64), String, f32)> {
                        let mut top1_score = 0.0_f32;
                        let mut top1_target: Option<(&(String, i64), String)> = None;
                        let mut top2_score = 0.0_f32;

                        for (target_key, unit_alias_pairs) in &fuzzy_targets {
                            let is_same_entry =
                                target_key.0 == entry.book_name && target_key.1 == entry.uid;
                            if same_book_only && target_key.0 != entry.book_name {
                                continue;
                            }
                            if !same_book_only && target_key.0 == entry.book_name {
                                continue;
                            }
                            if is_same_entry && mention.source_unit_id.is_empty() {
                                continue;
                            }

                            let mut best_for_target = 0.0_f32;
                            let mut winning_units = Vec::<String>::new();
                            for (target_u_id, target_norm) in unit_alias_pairs {
                                if is_same_entry
                                    && (target_u_id.is_empty()
                                        || target_u_id == &mention.source_unit_id)
                                {
                                    continue;
                                }
                                let score =
                                    cjk_variant_similarity(&mention.mention_norm, target_norm);
                                if score > best_for_target + 1e-5 {
                                    best_for_target = score;
                                    winning_units.clear();
                                    if !target_u_id.is_empty() {
                                        winning_units.push(target_u_id.clone());
                                    }
                                } else if score > 0.0
                                    && (score - best_for_target).abs() <= 1e-5
                                    && !target_u_id.is_empty()
                                    && !winning_units.contains(target_u_id)
                                {
                                    winning_units.push(target_u_id.clone());
                                }
                            }
                            if best_for_target <= 0.0 {
                                continue;
                            }
                            let resolved_unit_id = if winning_units.len() == 1 {
                                winning_units[0].clone()
                            } else {
                                String::new()
                            };
                            if is_same_entry && resolved_unit_id.is_empty() {
                                continue;
                            }

                            if best_for_target > top1_score {
                                top2_score = top1_score;
                                top1_score = best_for_target;
                                top1_target = Some((target_key, resolved_unit_id));
                            } else if best_for_target > top2_score {
                                top2_score = best_for_target;
                            }
                        }

                        if let Some((target_key, target_unit_id)) = top1_target
                            && top1_score >= FUZZY_MATCH_MIN_SCORE
                            && (top1_score - top2_score) >= FUZZY_MATCH_MIN_MARGIN
                        {
                            Some((target_key, target_unit_id, top1_score))
                        } else {
                            None
                        }
                    };

                let fuzzy_winner = if mention
                    .mention_norm
                    .chars()
                    .filter(|&c| is_cjk_char(c))
                    .count()
                    >= 2
                {
                    find_fuzzy_winner(true).or_else(|| find_fuzzy_winner(false))
                } else {
                    None
                };

                if let Some(((target_book, target_uid), target_unit_id, top1_score)) = fuzzy_winner
                {
                    let confidence =
                        (top1_score * FUZZY_CONFIDENCE_SCALE).min(FUZZY_CONFIDENCE_CAP);
                    record_edge(
                        &mut edge_map,
                        CompiledDependencyEdge {
                            source_book: entry.book_name.clone(),
                            source_uid: entry.uid,
                            source_unit_id: mention.source_unit_id.clone(),
                            target_book: target_book.clone(),
                            target_uid: *target_uid,
                            target_unit_id,
                            relation: mention.relation,
                            polarity: mention.polarity,
                            confidence,
                            activation_confidence: mention.activation_confidence,
                            activation_condition: mention.activation_condition.clone(),
                            resolution_source: EdgeResolutionSource::FuzzyAlias,
                            matched_mention: mention.mention_raw.clone(),
                        },
                    );
                    continue;
                }

                // Tier 3: Unresolved mention deferred to compile-time dense vector or LLM linking.
                unresolved_mentions.push((entry.book_name.clone(), entry.uid, mention));
            }

            // Direct unit-text scan against corpus normalized aliases so unbracketed mentions not
            // preceded by a trigger verb (e.g. "旧版月蚀仪式已废止" / "传闻百年前或许有人提及过月蚀仪式"
            // / "与赤月血脉共鸣") resolve deterministically with full prefix + suffix semantics.
            let unit_text = if unit.title.is_empty() {
                unit.compact_text.clone()
            } else if unit.compact_text.is_empty() {
                unit.title.clone()
            } else {
                format!("{}\n{}", unit.title, unit.compact_text)
            };
            if unit_text.trim().is_empty() {
                continue;
            }
            let (cleaned_text, unit_norm, char_spans) = normalize_for_direct_scan(&unit_text);
            if unit_norm.is_empty() {
                continue;
            }

            for scan_match in
                direct_scan_index.scan_unit_text(&cleaned_text, &unit_norm, &char_spans)
            {
                let alias_entry = &direct_scan_index.entries[scan_match.corpus_idx];
                if unit_self_aliases.contains(&alias_entry.alias_norm) {
                    continue;
                }

                let candidates = resolve_exact_targets_for_source(
                    &entry.book_name,
                    entry.uid,
                    &unit.unit_id,
                    &alias_entry.targets,
                );
                if candidates.is_empty() {
                    continue;
                }

                let (ctx_start, ctx_end, is_bracketed) = expand_enclosing_callout_brackets(
                    &cleaned_text,
                    scan_match.byte_start,
                    scan_match.byte_end,
                );
                let semantics = infer_dependency_semantics(
                    &cleaned_text[..ctx_start],
                    &cleaned_text[ctx_end..],
                    is_bracketed,
                );
                let matched_slice = &cleaned_text[scan_match.byte_start..scan_match.byte_end];
                let matched_slice_clean = strip_outer_brackets_and_quotes(matched_slice);

                let is_unique = candidates.len() == 1 && !candidates[0].ambiguous_within_entry;
                let confidence = if is_unique {
                    EXACT_UNIQUE_EDGE_CONFIDENCE
                } else {
                    EXACT_AMBIGUOUS_EDGE_CONFIDENCE
                };

                for candidate in candidates {
                    let exact_raw = candidate.raws.iter().copied().find(|raw| {
                        !raw.is_empty()
                            && strip_outer_brackets_and_quotes(raw) == matched_slice_clean
                    });
                    let (resolution_source, matched_mention) = match exact_raw {
                        Some(raw) => (EdgeResolutionSource::ExactAlias, raw.to_string()),
                        None => (
                            EdgeResolutionSource::NormalizedAlias,
                            matched_slice_clean.to_string(),
                        ),
                    };
                    record_edge(
                        &mut edge_map,
                        CompiledDependencyEdge {
                            source_book: entry.book_name.clone(),
                            source_uid: entry.uid,
                            source_unit_id: unit.unit_id.clone(),
                            target_book: candidate.target_book.to_string(),
                            target_uid: candidate.target_uid,
                            target_unit_id: candidate.target_unit_id,
                            relation: semantics.relation,
                            polarity: semantics.polarity,
                            confidence,
                            activation_confidence: semantics.activation_confidence,
                            activation_condition: semantics.activation_condition.clone(),
                            resolution_source,
                            matched_mention,
                        },
                    );
                }
            }
        }
    }

    let mut resolved_edges: Vec<CompiledDependencyEdge> = edge_map.into_values().collect();
    resolved_edges.sort_by(|a, b| {
        a.source_book
            .cmp(&b.source_book)
            .then_with(|| a.source_uid.cmp(&b.source_uid))
            .then_with(|| a.source_unit_id.cmp(&b.source_unit_id))
            .then_with(|| b.confidence.total_cmp(&a.confidence))
            .then_with(|| b.activation_confidence.total_cmp(&a.activation_confidence))
            .then_with(|| a.target_book.cmp(&b.target_book))
            .then_with(|| a.target_uid.cmp(&b.target_uid))
            .then_with(|| a.target_unit_id.cmp(&b.target_unit_id))
            .then_with(|| a.relation.as_str().cmp(b.relation.as_str()))
            .then_with(|| a.polarity.as_str().cmp(b.polarity.as_str()))
    });

    (resolved_edges, unresolved_mentions)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::world_info::compiler::UnitKind;

    fn make_world_entry(
        book: &str,
        uid: i64,
        comment: &str,
        keys: &[&str],
        secondary_keys: &[&str],
        content: &str,
    ) -> WorldEntry {
        let mut entry = WorldEntry::new_default(book, uid, 1_700_000_000_000);
        entry.comment = comment.to_string();
        entry.keys = keys.iter().map(|s| (*s).to_string()).collect();
        entry.secondary_keys = secondary_keys.iter().map(|s| (*s).to_string()).collect();
        entry.content = content.to_string();
        entry
    }

    fn make_unit(book: &str, uid: i64, suffix: &str, title: &str, text: &str) -> CompiledUnit {
        CompiledUnit {
            unit_id: format!("{book}#{uid}#{suffix}"),
            book_name: book.to_string(),
            uid,
            content_sha256: format!("sha-{uid}"),
            unit_kind: UnitKind::EntityFacet,
            facet: "core".to_string(),
            domain_slot: "entity:core".to_string(),
            exclusive_group: String::new(),
            title: title.to_string(),
            compact_text: text.to_string(),
            activation_condition: String::new(),
            termination_condition: String::new(),
            trigger_intents: Vec::new(),
            byte_start: 0,
            byte_end: text.len(),
            token_count: 20,
            requires_runtime_eval: false,
        }
    }

    #[test]
    fn normalize_entity_token_and_strip_classical_particles_work_as_specified() {
        assert_eq!(normalize_entity_token("月蚀 仪式"), "月蚀仪式");
        assert_eq!(normalize_entity_token("【月蚀仪式】"), "月蚀仪式");
        assert_eq!(
            normalize_entity_token("《Eclipse　Ritual》"),
            "eclipseritual"
        );
        assert_eq!(
            normalize_entity_token("「月蚀」 <!-- ACU_SKILL_META_START {} ACU_SKILL_META_END -->"),
            "月蚀"
        );
        assert_eq!(
            normalize_entity_token("ＡＢＣ（Test） “Quote” 'Raw' @@policy:direct"),
            "abctestquoteraw"
        );

        assert_eq!(strip_classical_particles("月蚀之仪"), "月蚀仪");
        assert_eq!(strip_classical_particles("古老的血月祭典"), "古老血月祭典");
        assert_eq!(
            strip_classical_particles("赤月·血脉—秘法_01"),
            "赤月血脉秘法01"
        );
    }

    #[test]
    fn extract_entry_entity_aliases_collects_specific_sources_and_filters_noise() {
        let entry = make_world_entry(
            "秘仪录",
            10,
            "月蚀仪式 <!-- ACU_SKILL_META_START {} ACU_SKILL_META_END -->",
            &["月蚀 仪式，赤月秘仪", "/月蚀.*/i", "风", "abc", "东西"],
            &["暗月法阵、血月仪轨"],
            "本条目介绍月蚀仪式（又称月蚀之仪），别名：银月禁典、赤潮秘礼。\n触发时需消耗理智。",
        );

        let (canonical, aliases) = extract_entry_entity_aliases(&entry, &[]);
        assert_eq!(canonical, "月蚀仪式");
        assert!(aliases.iter().all(|a| a.unit_id.is_empty()));

        let by_norm: HashMap<&str, (&str, &str)> = aliases
            .iter()
            .map(|a| {
                (
                    a.alias_norm.as_str(),
                    (a.alias_raw.as_str(), a.alias_source.as_str()),
                )
            })
            .collect();

        assert_eq!(by_norm.get("月蚀仪式"), Some(&("月蚀仪式", "comment")));
        assert_eq!(by_norm.get("赤月秘仪"), Some(&("赤月秘仪", "key")));
        assert_eq!(
            by_norm.get("暗月法阵"),
            Some(&("暗月法阵", "secondary_key"))
        );
        assert_eq!(
            by_norm.get("血月仪轨"),
            Some(&("血月仪轨", "secondary_key"))
        );
        assert_eq!(by_norm.get("月蚀之仪"), Some(&("月蚀之仪", "inline_alias")));
        assert_eq!(by_norm.get("银月禁典"), Some(&("银月禁典", "inline_alias")));
        assert_eq!(by_norm.get("赤潮秘礼"), Some(&("赤潮秘礼", "inline_alias")));

        // Regex, ultra-short, and generic terms are filtered out.
        assert!(!by_norm.contains_key("/月蚀.*/i"));
        assert!(!by_norm.contains_key("风"));
        assert!(!by_norm.contains_key("abc"));
        assert!(!by_norm.contains_key("东西"));
    }

    #[test]
    fn resolves_exact_normalized_fuzzy_inline_and_defers_paraphrase() {
        let target_ritual = make_world_entry(
            "秘仪录",
            1,
            "月蚀仪式",
            &["月蚀仪式"],
            &[],
            "月蚀仪式会令月光化作绯红。",
        );
        let target_bloodline = make_world_entry(
            "秘仪录",
            2,
            "赤月血脉",
            &["赤月血脉"],
            &[],
            "流淌在古老氏族体内的血脉。",
        );
        let source_exact = make_world_entry(
            "秘仪录",
            10,
            "血石祭坛",
            &["血石祭坛"],
            &[],
            "触碰祭坛会唤醒月蚀仪式，具体后果见下文。",
        );
        let source_spaced = make_world_entry(
            "秘仪录",
            11,
            "裂隙石碑",
            &["裂隙石碑"],
            &[],
            "石碑碎裂时将唤醒月蚀 仪式，导致全城陷入永夜。",
        );
        let source_fuzzy = make_world_entry(
            "秘仪录",
            12,
            "旧纪元残页",
            &["旧纪元残页"],
            &[],
            "咏唱咒文会唤醒月蚀之仪，具体后果难以估量。",
        );
        let source_paraphrase = make_world_entry(
            "秘仪录",
            13,
            "隐秘祷文",
            &["隐秘祷文"],
            &[],
            "禁忌祷文会唤醒古老的血月祭典，且与赤月血脉共鸣。",
        );

        let u_exact = [make_unit(
            "秘仪录",
            10,
            "u00:core",
            "血石祭坛",
            "触碰祭坛会唤醒月蚀仪式，具体后果见下文。",
        )];
        let u_spaced = [make_unit(
            "秘仪录",
            11,
            "u00:core",
            "裂隙石碑",
            "石碑碎裂时将唤醒月蚀 仪式，导致全城陷入永夜。",
        )];
        let u_fuzzy = [make_unit(
            "秘仪录",
            12,
            "u00:core",
            "旧纪元残页",
            "咏唱咒文会唤醒月蚀之仪，具体后果难以估量。",
        )];
        let u_paraphrase = [make_unit(
            "秘仪录",
            13,
            "u00:core",
            "隐秘祷文",
            "禁忌祷文会唤醒古老的血月祭典，且与赤月血脉共鸣。",
        )];

        let mut all_aliases = Vec::new();
        for entry in [
            &target_ritual,
            &target_bloodline,
            &source_exact,
            &source_spaced,
            &source_fuzzy,
            &source_paraphrase,
        ] {
            let (_, aliases) = extract_entry_entity_aliases(entry, &[]);
            all_aliases.extend(aliases);
        }

        let book_entries: Vec<(&WorldEntry, &[CompiledUnit])> = vec![
            (&source_exact, &u_exact),
            (&source_spaced, &u_spaced),
            (&source_fuzzy, &u_fuzzy),
            (&source_paraphrase, &u_paraphrase),
        ];

        let (edges, unresolved) = resolve_dependency_edges_locally(&book_entries, &all_aliases);

        // 1. "月蚀仪式" -> ExactAlias (0.96)
        let exact_edge = edges
            .iter()
            .find(|e| e.source_uid == 10 && e.target_uid == 1)
            .expect("exact alias edge expected");
        assert_eq!(exact_edge.relation, DependencyRelation::Triggers);
        assert_eq!(exact_edge.polarity, DependencyPolarity::Positive);
        assert_eq!(
            exact_edge.resolution_source,
            EdgeResolutionSource::ExactAlias
        );
        assert!((exact_edge.confidence - 0.96).abs() < 1e-5);
        assert!(exact_edge.is_auto_expandable_in_closure());

        // 2. "月蚀 仪式" -> NormalizedAlias (0.96)
        let spaced_edge = edges
            .iter()
            .find(|e| e.source_uid == 11 && e.target_uid == 1)
            .expect("normalized alias edge expected");
        assert_eq!(spaced_edge.relation, DependencyRelation::Triggers);
        assert_eq!(spaced_edge.polarity, DependencyPolarity::Positive);
        assert_eq!(
            spaced_edge.resolution_source,
            EdgeResolutionSource::NormalizedAlias
        );
        assert!((spaced_edge.confidence - 0.96).abs() < 1e-5);
        assert!(spaced_edge.is_auto_expandable_in_closure());

        // 3. "月蚀之仪" -> FuzzyAlias (>= 0.74 score -> high-confidence local closure >= 0.72)
        let fuzzy_score = cjk_variant_similarity("月蚀之仪", "月蚀仪式");
        assert!(
            fuzzy_score >= 0.74,
            "expected cjk_variant_similarity('月蚀之仪', '月蚀仪式') >= 0.74, got {fuzzy_score}"
        );
        let fuzzy_edge = edges
            .iter()
            .find(|e| e.source_uid == 12 && e.target_uid == 1)
            .expect("fuzzy alias edge expected");
        assert_eq!(fuzzy_edge.relation, DependencyRelation::Triggers);
        assert_eq!(fuzzy_edge.polarity, DependencyPolarity::Positive);
        assert_eq!(
            fuzzy_edge.resolution_source,
            EdgeResolutionSource::FuzzyAlias
        );
        assert!(
            fuzzy_edge.confidence >= DEPENDENCY_CLOSURE_HIGH_CONFIDENCE,
            "fuzzy confidence {} must meet high-confidence closure threshold {}",
            fuzzy_edge.confidence,
            DEPENDENCY_CLOSURE_HIGH_CONFIDENCE
        );
        assert!(fuzzy_edge.is_auto_expandable_in_closure());

        // 4. Direct unbracketed mention "与赤月血脉共鸣" resolves deterministically to target #2
        //    with bare-prose activation confidence (0.60) so Agent decides rather than auto-dumping.
        let direct_edge = edges
            .iter()
            .find(|e| e.source_uid == 13 && e.target_uid == 2)
            .expect("direct unbracketed scan edge for 赤月血脉 expected");
        assert_eq!(direct_edge.relation, DependencyRelation::References);
        assert_eq!(direct_edge.polarity, DependencyPolarity::Positive);
        assert_eq!(
            direct_edge.resolution_source,
            EdgeResolutionSource::ExactAlias
        );
        assert!((direct_edge.confidence - 0.96).abs() < 1e-5);
        assert!((direct_edge.activation_confidence - 0.60).abs() < 1e-5);
        assert!(direct_edge.is_uncertain_for_agent());
        assert!(!direct_edge.is_auto_expandable_in_closure());

        // 5. Pure paraphrase "古老的血月祭典" is NOT falsely forced onto "月蚀仪式"; it is
        //    emitted cleanly in `unresolved_mentions` with context for dense vector linking!
        assert!(
            !edges
                .iter()
                .any(|e| e.source_uid == 13 && e.target_uid == 1),
            "paraphrase must not be falsely matched locally to 月蚀仪式"
        );
        let paraphrase_mention = unresolved
            .iter()
            .find(|(book, uid, m)| {
                book == "秘仪录" && *uid == 13 && m.mention_norm == "古老的血月祭典"
            })
            .expect("paraphrase mention must be emitted in unresolved_mentions");
        assert_eq!(paraphrase_mention.2.relation, DependencyRelation::Triggers);
        assert_eq!(paraphrase_mention.2.polarity, DependencyPolarity::Positive);
        assert!(
            paraphrase_mention
                .2
                .context_snippet
                .contains("古老的血月祭典")
        );
    }

    #[test]
    fn inline_alias_declaration_resolves_as_exact_alias() {
        let target = make_world_entry(
            "秘仪录",
            1,
            "月蚀仪式",
            &["月蚀仪式"],
            &[],
            "月蚀仪式（又称月蚀之仪）是古纪元遗留的禁术。",
        );
        let source = make_world_entry(
            "秘仪录",
            2,
            "黑曜印记",
            &["黑曜印记"],
            &[],
            "印记破碎将唤醒月蚀之仪，须立刻撤离。",
        );
        let source_units = [make_unit(
            "秘仪录",
            2,
            "u00:core",
            "黑曜印记",
            "印记破碎将唤醒月蚀之仪，须立刻撤离。",
        )];

        let mut all_aliases = Vec::new();
        all_aliases.extend(extract_entry_entity_aliases(&target, &[]).1);
        all_aliases.extend(extract_entry_entity_aliases(&source, &source_units).1);

        let (edges, unresolved) =
            resolve_dependency_edges_locally(&[(&source, &source_units)], &all_aliases);

        let edge = edges
            .iter()
            .find(|e| e.source_uid == 2 && e.target_uid == 1)
            .expect("inline alias edge expected");
        assert_eq!(edge.resolution_source, EdgeResolutionSource::ExactAlias);
        assert!((edge.confidence - 0.96).abs() < 1e-5);
        assert_eq!(edge.relation, DependencyRelation::Triggers);
        assert_eq!(edge.polarity, DependencyPolarity::Positive);
        assert!(edge.is_auto_expandable_in_closure());
        assert!(unresolved.is_empty());
    }

    #[test]
    fn ambiguous_exact_and_fuzzy_matches_and_status_bars_behave_safely() {
        let t1 = make_world_entry("书A", 1, "猩红契约", &["猩红契约"], &[], "版本一");
        let t2 = make_world_entry("书B", 2, "猩红契约", &["猩红契约"], &[], "版本二");
        let src_cross = make_world_entry(
            "书C",
            9,
            "仪式导引",
            &["仪式导引"],
            &[],
            "状态【HP=100｜MP=50】，另须遵循[机制]:猩红契约。",
        );
        let units_cross = [make_unit(
            "书C",
            9,
            "u00:core",
            "仪式导引",
            "状态【HP=100｜MP=50】，另须遵循[机制]:猩红契约。",
        )];
        let src_local = make_world_entry(
            "书A",
            10,
            "秘术启动章程",
            &["秘术启动章程"],
            &[],
            "启动时唤醒猩红契约。",
        );
        let units_local = [make_unit(
            "书A",
            10,
            "u00:core",
            "秘术启动章程",
            "启动时唤醒猩红契约。",
        )];

        let mut all_aliases = Vec::new();
        all_aliases.extend(extract_entry_entity_aliases(&t1, &[]).1);
        all_aliases.extend(extract_entry_entity_aliases(&t2, &[]).1);
        all_aliases.extend(extract_entry_entity_aliases(&src_cross, &units_cross).1);
        all_aliases.extend(extract_entry_entity_aliases(&src_local, &units_local).1);

        let (edges, unresolved) = resolve_dependency_edges_locally(
            &[(&src_cross, &units_cross), (&src_local, &units_local)],
            &all_aliases,
        );

        // Status bar template is ignored; cross-book homonym with no same-book match emits 0.60 edges to both targets.
        assert!(unresolved.is_empty());
        let cross_edges: Vec<&CompiledDependencyEdge> = edges
            .iter()
            .filter(|e| e.source_book == "书C" && e.source_uid == 9)
            .collect();
        assert_eq!(cross_edges.len(), 2);
        assert!(
            cross_edges
                .iter()
                .all(|e| (e.confidence - 0.60).abs() < 1e-5)
        );
        assert!(
            cross_edges
                .iter()
                .all(|e| e.confidence >= DEPENDENCY_UNCERTAIN_MIN_CONFIDENCE)
        );
        assert!(
            cross_edges
                .iter()
                .all(|e| e.confidence < DEPENDENCY_CLOSURE_HIGH_CONFIDENCE)
        );

        // Same-book lexical scope precedence: `书A:10` resolves unambiguously to `书A:1` at 0.96
        // even though `书B:2` shares the same name `猩红契约`.
        let local_edges: Vec<&CompiledDependencyEdge> = edges
            .iter()
            .filter(|e| e.source_book == "书A" && e.source_uid == 10)
            .collect();
        assert_eq!(local_edges.len(), 1);
        assert_eq!(local_edges[0].target_book, "书A");
        assert_eq!(local_edges[0].target_uid, 1);
        assert!((local_edges[0].confidence - 0.96).abs() < 1e-5);

        // Distinct leading CJK roots must never fuzzy-match (e.g. 红宝石戒指 vs 蓝宝石戒指).
        assert_eq!(cjk_variant_similarity("红宝石戒指", "蓝宝石戒指"), 0.0);
        assert_eq!(cjk_variant_similarity("古老的血月祭典", "月蚀仪式"), 0.0);
    }

    #[test]
    fn direct_scan_exact_alias_upgrades_suffix_trimmed_fuzzy_mention_in_place() {
        let bloodline = make_world_entry(
            "秘仪录",
            30,
            "赤月血脉",
            &["赤月血脉"],
            &[],
            "血脉苏醒后，必须进行血脉觉醒检定，否则陷入狂化。",
        );
        let check = make_world_entry(
            "秘仪录",
            40,
            "血脉觉醒检定",
            &["血脉觉醒检定"],
            &[],
            "检定公式：2d6 + 意志 >= 9。",
        );
        let bloodline_units = [make_unit(
            "秘仪录",
            30,
            "u00:core",
            "赤月血脉",
            "血脉苏醒后，必须进行血脉觉醒检定，否则陷入狂化。",
        )];
        let check_units = [make_unit(
            "秘仪录",
            40,
            "u00:core",
            "血脉觉醒检定",
            "检定公式：2d6 + 意志 >= 9。",
        )];

        let mut all_aliases = Vec::new();
        all_aliases.extend(extract_entry_entity_aliases(&bloodline, &bloodline_units).1);
        all_aliases.extend(extract_entry_entity_aliases(&check, &check_units).1);

        let (edges, _) = resolve_dependency_edges_locally(
            &[(&bloodline, &bloodline_units), (&check, &check_units)],
            &all_aliases,
        );

        let matching: Vec<&CompiledDependencyEdge> = edges
            .iter()
            .filter(|e| e.source_uid == 30 && e.target_uid == 40)
            .collect();
        assert_eq!(
            matching.len(),
            1,
            "exact direct-scan upgrade must replace the weaker fuzzy edge without duplicates: {matching:?}"
        );
        assert_eq!(
            matching[0].resolution_source,
            EdgeResolutionSource::ExactAlias
        );
        assert!((matching[0].confidence - 0.96).abs() < 1e-5);
        assert_eq!(matching[0].relation, DependencyRelation::Requires);
        assert_eq!(matching[0].polarity, DependencyPolarity::Positive);
        assert!(matching[0].is_auto_expandable_in_closure());
        assert_eq!(matching[0].matched_mention, "血脉觉醒检定");
    }

    #[test]
    fn codex_experiment_1_polarity_obsolescence_and_uncertainty_semantics() {
        let ritual = make_world_entry(
            "秘仪录",
            100,
            "月蚀仪式",
            &["月蚀仪式"],
            &[],
            "月蚀仪式会令月光化作绯红。",
        );
        let src_positive = make_world_entry(
            "秘仪录",
            101,
            "染血银匕",
            &["染血银匕"],
            &[],
            "银匕沾染鲜血时，会立刻唤醒月蚀仪式。",
        );
        let src_negated = make_world_entry(
            "秘仪录",
            102,
            "温热银匕",
            &["温热银匕"],
            &[],
            "银匕只会微微发热，绝不会触发月蚀仪式。",
        );
        let src_deprecated = make_world_entry(
            "秘仪录",
            103,
            "修订公告",
            &["修订公告"],
            &[],
            "旧版月蚀仪式已废止。",
        );
        let src_uncertain = make_world_entry(
            "秘仪录",
            104,
            "古老传闻",
            &["古老传闻"],
            &[],
            "传闻百年前或许有人提及过月蚀仪式。",
        );
        let src_bracketed = make_world_entry(
            "秘仪录",
            105,
            "圣殿索引",
            &["圣殿索引"],
            &[],
            "关联条目：【月蚀仪式】。",
        );
        let src_double_neg = make_world_entry(
            "秘仪录",
            106,
            "特殊豁免",
            &["特殊豁免"],
            &[],
            "除非持有圣印，否则不会触发月蚀仪式。",
        );

        let u_pos = [make_unit(
            "秘仪录",
            101,
            "u00:core",
            "染血银匕",
            "银匕沾染鲜血时，会立刻唤醒月蚀仪式。",
        )];
        let u_neg = [make_unit(
            "秘仪录",
            102,
            "u00:core",
            "温热银匕",
            "银匕只会微微发热，绝不会触发月蚀仪式。",
        )];
        let u_dep = [make_unit(
            "秘仪录",
            103,
            "u00:core",
            "修订公告",
            "旧版月蚀仪式已废止。",
        )];
        let u_unc = [make_unit(
            "秘仪录",
            104,
            "u00:core",
            "古老传闻",
            "传闻百年前或许有人提及过月蚀仪式。",
        )];
        let u_brk = [make_unit(
            "秘仪录",
            105,
            "u00:core",
            "圣殿索引",
            "关联条目：【月蚀仪式】。",
        )];
        let u_dneg = [make_unit(
            "秘仪录",
            106,
            "u00:core",
            "特殊豁免",
            "除非持有圣印，否则不会触发月蚀仪式。",
        )];

        let mut all_aliases = Vec::new();
        for entry in [
            &ritual,
            &src_positive,
            &src_negated,
            &src_deprecated,
            &src_uncertain,
            &src_bracketed,
            &src_double_neg,
        ] {
            all_aliases.extend(extract_entry_entity_aliases(entry, &[]).1);
        }

        let (edges, _) = resolve_dependency_edges_locally(
            &[
                (&src_positive, &u_pos),
                (&src_negated, &u_neg),
                (&src_deprecated, &u_dep),
                (&src_uncertain, &u_unc),
                (&src_bracketed, &u_brk),
                (&src_double_neg, &u_dneg),
            ],
            &all_aliases,
        );

        // 1. Positive trigger with gameplay condition -> auto-expandable!
        let e_pos = edges
            .iter()
            .find(|e| e.source_uid == 101 && e.target_uid == 100)
            .expect("positive trigger edge expected");
        assert_eq!(e_pos.relation, DependencyRelation::Triggers);
        assert_eq!(e_pos.polarity, DependencyPolarity::Positive);
        assert!(e_pos.confidence >= 0.90);
        assert!(e_pos.activation_confidence >= 0.90);
        assert_eq!(e_pos.activation_condition, "银匕沾染鲜血时");
        assert!(!e_pos.is_suppressed_in_closure());
        assert!(e_pos.is_auto_expandable_in_closure());
        assert!(!e_pos.is_uncertain_for_agent());

        // 2. Negated trigger -> suppressed in closure!
        let e_neg = edges
            .iter()
            .find(|e| e.source_uid == 102 && e.target_uid == 100)
            .expect("negated edge expected");
        assert_eq!(e_neg.polarity, DependencyPolarity::Negated);
        assert!(e_neg.activation_confidence < 0.10);
        assert!(e_neg.is_suppressed_in_closure());
        assert!(!e_neg.is_auto_expandable_in_closure());
        assert!(!e_neg.is_uncertain_for_agent());

        // 3. Deprecated / obsolete without brackets -> Supersedes + DeprecatedOrSuperseded!
        let e_dep = edges
            .iter()
            .find(|e| e.source_uid == 103 && e.target_uid == 100)
            .expect("deprecated edge expected");
        assert_eq!(e_dep.relation, DependencyRelation::Supersedes);
        assert_eq!(e_dep.polarity, DependencyPolarity::DeprecatedOrSuperseded);
        assert!(e_dep.activation_confidence < 0.10);
        assert!(e_dep.is_suppressed_in_closure());
        assert!(!e_dep.is_auto_expandable_in_closure());
        assert!(!e_dep.is_uncertain_for_agent());

        // 4. Speculative / hearsay -> Uncertain, routed to Agent rather than auto-dumped!
        let e_unc = edges
            .iter()
            .find(|e| e.source_uid == 104 && e.target_uid == 100)
            .expect("uncertain hearsay edge expected");
        assert_eq!(e_unc.polarity, DependencyPolarity::Uncertain);
        assert!(e_unc.activation_confidence < DEPENDENCY_CLOSURE_HIGH_CONFIDENCE);
        assert!(!e_unc.activation_condition.is_empty());
        assert!(!e_unc.is_suppressed_in_closure());
        assert!(!e_unc.is_auto_expandable_in_closure());
        assert!(e_unc.is_uncertain_for_agent());

        // 5. Explicit bracketed callout without verb -> positive 0.82, auto-expandable!
        let e_brk = edges
            .iter()
            .find(|e| e.source_uid == 105 && e.target_uid == 100)
            .expect("bracketed callout edge expected");
        assert_eq!(e_brk.polarity, DependencyPolarity::Positive);
        assert!((e_brk.activation_confidence - 0.82).abs() < 1e-5);
        assert!(e_brk.is_auto_expandable_in_closure());

        // 6. Exception ("除非...否则不会触发") -> Uncertain (0.58) so Agent decides!
        let e_dneg = edges
            .iter()
            .find(|e| e.source_uid == 106 && e.target_uid == 100)
            .expect("exception-guarded edge expected");
        assert_eq!(e_dneg.polarity, DependencyPolarity::Uncertain);
        assert!((e_dneg.activation_confidence - 0.58).abs() < 1e-5);
        assert_eq!(e_dneg.activation_condition, "除非持有圣印");
        assert!(e_dneg.is_uncertain_for_agent());
        assert!(!e_dneg.is_auto_expandable_in_closure());

        // Direct checks on `infer_dependency_semantics` for English, bare prose, double-negation,
        // suffix negation, and downstream-effect guards.
        let en_neg = infer_dependency_semantics("This blade will not trigger ", ".", false);
        assert_eq!(en_neg.polarity, DependencyPolarity::Negated);
        let en_suffix_neg = infer_dependency_semantics("The ", " does not apply here.", false);
        assert_eq!(en_suffix_neg.polarity, DependencyPolarity::Negated);
        let en_dep = infer_dependency_semantics("Legacy ", " is deprecated and retired.", false);
        assert_eq!(en_dep.relation, DependencyRelation::Supersedes);
        assert_eq!(en_dep.polarity, DependencyPolarity::DeprecatedOrSuperseded);
        let bare_prose = infer_dependency_semantics("书架上落灰的", "典籍。", false);
        assert_eq!(bare_prose.polarity, DependencyPolarity::Positive);
        assert!((bare_prose.activation_confidence - 0.60).abs() < 1e-5);
        let double_neg = infer_dependency_semantics("不得不触发", "。", false);
        assert_eq!(double_neg.polarity, DependencyPolarity::Uncertain);
        assert!((double_neg.activation_confidence - 0.58).abs() < 1e-5);
        let suffix_exc = infer_dependency_semantics("不会触发", "，除非满月。", false);
        assert_eq!(suffix_exc.polarity, DependencyPolarity::Uncertain);
        assert_eq!(suffix_exc.activation_condition, "除非满月");
        let downstream_guard = infer_dependency_semantics("会立刻唤醒", "后使护盾无效。", false);
        assert_eq!(downstream_guard.polarity, DependencyPolarity::Positive);
        assert!((downstream_guard.activation_confidence - 0.95).abs() < 1e-5);
        let unabolished = infer_dependency_semantics("尚未废止的", "可继续执行。", false);
        assert_ne!(
            unabolished.polarity,
            DependencyPolarity::DeprecatedOrSuperseded
        );
    }

    #[test]
    fn codex_experiment_2_multi_unit_mega_entry_unit_to_unit_precision() {
        let weapons_entry = make_world_entry(
            "秘仪录",
            200,
            "武器图鉴",
            &["武器图鉴", "银匕", "赤色长剑"],
            &[],
            "",
        );
        let mut weapon_units = Vec::with_capacity(15);
        weapon_units.push(make_unit(
            "秘仪录",
            200,
            "u00:core",
            "武器图鉴 · 银匕",
            "银匕只是普通的防身短刃，不会产生任何异常反应。",
        ));
        for idx in 1..14 {
            weapon_units.push(make_unit(
                "秘仪录",
                200,
                &format!("u{idx:02}:core"),
                &format!("武器图鉴 · 常规兵器{idx:02}"),
                &format!("常规兵器{idx:02}由精钢锻造，无附魔效果。"),
            ));
        }
        weapon_units.push(make_unit(
            "秘仪录",
            200,
            "u14:core",
            "武器图鉴 · 赤色长剑",
            "赤色长剑沾染鲜血时，会立刻唤醒月蚀仪式。",
        ));

        let rituals_entry = make_world_entry(
            "秘仪录",
            300,
            "仪式百科",
            &["仪式百科", "月蚀仪式", "召唤仪式"],
            &[],
            "",
        );
        let ritual_units = vec![
            make_unit(
                "秘仪录",
                300,
                "u00:core",
                "仪式百科 · 月蚀仪式",
                "月蚀仪式（又称月蚀之仪）会令月光化作绯红。",
            ),
            make_unit(
                "秘仪录",
                300,
                "u01:core",
                "仪式百科 · 召唤仪式",
                "召唤仪式用于呼唤星界使魔。",
            ),
            make_unit(
                "秘仪录",
                300,
                "u02:core",
                "仪式百科 · core #3",
                "补充说明段落。",
            ),
        ];

        let (_, weapon_aliases) = extract_entry_entity_aliases(&weapons_entry, &weapon_units);
        let (_, ritual_aliases) = extract_entry_entity_aliases(&rituals_entry, &ritual_units);

        // Verify unit-scoped alias extraction handles `build_unit_title`'s `" · "` prefix,
        // inline unit aliases, and skips synthetic `core #3` fallback titles.
        assert!(
            ritual_aliases.iter().any(|a| {
                a.alias_norm == "月蚀仪式" && a.unit_id == "秘仪录#300#u00:core"
            })
        );
        assert!(
            ritual_aliases.iter().any(|a| {
                a.alias_norm == "月蚀之仪" && a.unit_id == "秘仪录#300#u00:core"
            })
        );
        assert!(
            ritual_aliases.iter().any(|a| {
                a.alias_norm == "召唤仪式" && a.unit_id == "秘仪录#300#u01:core"
            })
        );
        assert!(
            !ritual_aliases
                .iter()
                .any(|a| a.unit_id == "秘仪录#300#u02:core"),
            "synthetic `core #3` unit title must not emit bogus aliases"
        );

        let mut all_aliases = Vec::new();
        all_aliases.extend(weapon_aliases);
        all_aliases.extend(ritual_aliases);

        let (edges, unresolved) = resolve_dependency_edges_locally(
            &[
                (&weapons_entry, &weapon_units),
                (&rituals_entry, &ritual_units),
            ],
            &all_aliases,
        );
        assert!(unresolved.is_empty());

        // Zero edge emitted on `u00:银匕`!
        assert!(
            !edges
                .iter()
                .any(|e| e.source_unit_id == "秘仪录#200#u00:core"),
            "u00:银匕 must have zero outgoing edges: {edges:?}"
        );

        // Exact Unit-to-Unit edge: `u14:赤色长剑` -> `u00:月蚀仪式`!
        let u14_edges: Vec<&CompiledDependencyEdge> = edges
            .iter()
            .filter(|e| e.source_unit_id == "秘仪录#200#u14:core")
            .collect();
        assert_eq!(
            u14_edges.len(),
            1,
            "expected exactly 1 edge from u14: {u14_edges:?}"
        );
        assert_eq!(u14_edges[0].target_book, "秘仪录");
        assert_eq!(u14_edges[0].target_uid, 300);
        assert_eq!(u14_edges[0].target_unit_id, "秘仪录#300#u00:core");
        assert_eq!(u14_edges[0].relation, DependencyRelation::Triggers);
        assert_eq!(u14_edges[0].polarity, DependencyPolarity::Positive);
        assert!((u14_edges[0].confidence - 0.96).abs() < 1e-5);
        assert!(u14_edges[0].is_auto_expandable_in_closure());
    }

    #[test]
    fn intra_entry_cross_unit_edges_work_while_self_loops_and_ambiguous_units_are_guarded() {
        let compendium = make_world_entry(
            "秘仪录",
            400,
            "秘仪大全",
            &["秘仪大全", "赤色长剑", "月蚀仪式"],
            &[],
            "",
        );
        let compendium_units = vec![
            make_unit(
                "秘仪录",
                400,
                "u00:core",
                "赤色长剑",
                "赤色长剑收录于秘仪大全，沾染鲜血时，会立刻唤醒月蚀仪式。",
            ),
            make_unit(
                "秘仪录",
                400,
                "u01:core",
                "月蚀仪式",
                "月蚀仪式会令天穹化作血色。",
            ),
        ];

        // Another entry where TWO different units claim the same alias ("禁忌印记").
        let ambiguous_entry = make_world_entry("秘仪录", 401, "印记合集", &["印记合集"], &[], "");
        let ambiguous_units = vec![
            make_unit("秘仪录", 401, "u00:core", "禁忌印记", "第一变体。"),
            make_unit("秘仪录", 401, "u01:core", "禁忌印记", "第二变体。"),
        ];
        let caller_entry = make_world_entry("秘仪录", 402, "古籍导引", &["古籍导引"], &[], "");
        let caller_units = vec![make_unit(
            "秘仪录",
            402,
            "u00:core",
            "古籍导引",
            "触发禁忌印记。",
        )];

        let mut all_aliases = Vec::new();
        all_aliases.extend(extract_entry_entity_aliases(&compendium, &compendium_units).1);
        all_aliases.extend(extract_entry_entity_aliases(&ambiguous_entry, &ambiguous_units).1);
        all_aliases.extend(extract_entry_entity_aliases(&caller_entry, &caller_units).1);

        let (edges, _) = resolve_dependency_edges_locally(
            &[
                (&compendium, &compendium_units),
                (&ambiguous_entry, &ambiguous_units),
                (&caller_entry, &caller_units),
            ],
            &all_aliases,
        );

        // 1. Intra-entry cross-unit edge `u00:赤色长剑 -> u01:月蚀仪式` IS allowed!
        let intra = edges
            .iter()
            .find(|e| {
                e.source_uid == 400
                    && e.source_unit_id == "秘仪录#400#u00:core"
                    && e.target_uid == 400
                    && e.target_unit_id == "秘仪录#400#u01:core"
            })
            .expect("intra-entry cross-unit edge u00 -> u01 expected");
        assert_eq!(intra.relation, DependencyRelation::Triggers);
        assert_eq!(intra.polarity, DependencyPolarity::Positive);
        assert!((intra.confidence - 0.96).abs() < 1e-5);

        // 2. Self-loops (`u -> u` or `u -> ""` within same entry) are NEVER emitted!
        assert!(
            !edges.iter().any(|e| {
                e.source_book == e.target_book
                    && e.source_uid == e.target_uid
                    && (e.target_unit_id.is_empty() || e.source_unit_id == e.target_unit_id)
            }),
            "self-loops must never be emitted: {edges:?}"
        );

        // 3. Ambiguous multi-unit target clears `target_unit_id` and lowers confidence to 0.60!
        let ambig = edges
            .iter()
            .find(|e| e.source_uid == 402 && e.target_uid == 401)
            .expect("ambiguous target edge expected");
        assert!(ambig.target_unit_id.is_empty());
        assert!((ambig.confidence - 0.60).abs() < 1e-5);
        assert!(ambig.is_uncertain_for_agent());
        assert!(!ambig.is_auto_expandable_in_closure());
    }

    #[test]
    fn causative_post_nominal_and_induce_verbs_resolve_triggers_with_negation_guard() {
        let ritual = make_world_entry(
            "秘仪录",
            501,
            "月蚀仪式",
            &["月蚀仪式"],
            &[],
            "并在三息之内强制令持有者体内的赤月血脉苏醒。",
        );
        let bloodline = make_world_entry(
            "秘仪录",
            502,
            "赤月血脉",
            &["赤月血脉"],
            &[],
            "紧接着便会引动血脉觉醒检定。",
        );
        let check = make_world_entry(
            "秘仪录",
            503,
            "血脉觉醒检定",
            &["血脉觉醒检定"],
            &[],
            "检定公式：2d6 + 意志 >= 9。",
        );
        let negated_src = make_world_entry(
            "秘仪录",
            504,
            "安魂银坠",
            &["安魂银坠"],
            &[],
            "佩戴银坠时绝不会令赤月血脉苏醒。",
        );
        let passive_src = make_world_entry(
            "秘仪录",
            505,
            "中继信标",
            &["中继信标"],
            &[],
            "一旦被安魂银坠触发，中继信标会亮起微光。",
        );

        let u_ritual = [make_unit(
            "秘仪录",
            501,
            "u00:core",
            "月蚀仪式",
            "并在三息之内强制令持有者体内的赤月血脉苏醒。",
        )];
        let u_bloodline = [make_unit(
            "秘仪录",
            502,
            "u00:core",
            "赤月血脉",
            "紧接着便会引动血脉觉醒检定。",
        )];
        let u_check = [make_unit(
            "秘仪录",
            503,
            "u00:core",
            "血脉觉醒检定",
            "检定公式：2d6 + 意志 >= 9。",
        )];
        let u_negated = [make_unit(
            "秘仪录",
            504,
            "u00:core",
            "安魂银坠",
            "佩戴银坠时绝不会令赤月血脉苏醒。",
        )];
        let u_passive = [make_unit(
            "秘仪录",
            505,
            "u00:core",
            "中继信标",
            "一旦被安魂银坠触发，中继信标会亮起微光。",
        )];

        let mut all_aliases = Vec::new();
        for (entry, units) in [
            (&ritual, u_ritual.as_slice()),
            (&bloodline, u_bloodline.as_slice()),
            (&check, u_check.as_slice()),
            (&negated_src, u_negated.as_slice()),
            (&passive_src, u_passive.as_slice()),
        ] {
            all_aliases.extend(extract_entry_entity_aliases(entry, units).1);
        }

        let (edges, _) = resolve_dependency_edges_locally(
            &[
                (&ritual, &u_ritual),
                (&bloodline, &u_bloodline),
                (&check, &u_check),
                (&negated_src, &u_negated),
                (&passive_src, &u_passive),
            ],
            &all_aliases,
        );

        // 1. Causative post-nominal trigger: "并在三息之内强制令持有者体内的赤月血脉苏醒。"
        let e_post_nominal = edges
            .iter()
            .find(|e| e.source_uid == 501 && e.target_uid == 502)
            .expect("causative post-nominal edge 501 -> 502 expected");
        assert_eq!(e_post_nominal.relation, DependencyRelation::Triggers);
        assert_eq!(e_post_nominal.polarity, DependencyPolarity::Positive);
        assert!(e_post_nominal.activation_confidence >= 0.90);
        assert!(e_post_nominal.is_auto_expandable_in_closure());

        // 2. Induce verb (`引动`): "紧接着便会引动血脉觉醒检定。"
        let e_induce = edges
            .iter()
            .find(|e| e.source_uid == 502 && e.target_uid == 503)
            .expect("induce verb edge 502 -> 503 expected");
        assert_eq!(e_induce.relation, DependencyRelation::Triggers);
        assert_eq!(e_induce.polarity, DependencyPolarity::Positive);
        assert!(e_induce.activation_confidence >= 0.90);
        assert!(e_induce.is_auto_expandable_in_closure());

        // 3. Negated causative post-nominal: "绝不会令赤月血脉苏醒" -> Negated & suppressed!
        let e_neg = edges
            .iter()
            .find(|e| e.source_uid == 504 && e.target_uid == 502)
            .expect("negated post-nominal edge 504 -> 502 expected");
        assert_eq!(e_neg.polarity, DependencyPolarity::Negated);
        assert!(e_neg.is_suppressed_in_closure());
        assert!(!e_neg.is_auto_expandable_in_closure());

        // 4. Passive agent ("一旦被安魂银坠触发") must NOT create a false reverse Triggers edge.
        let e_passive = edges
            .iter()
            .find(|e| e.source_uid == 505 && e.target_uid == 504)
            .expect("passive mention edge 505 -> 504 expected");
        assert_eq!(e_passive.relation, DependencyRelation::References);
        assert!(!e_passive.is_auto_expandable_in_closure());

        // 5. Direct semantic checks for speculation, English post-nominal, and downstream break.
        let spec = infer_dependency_semantics("或许会令", "苏醒。", false);
        assert_eq!(spec.polarity, DependencyPolarity::Uncertain);
        let en_post = infer_dependency_semantics("When blood falls, ", " awakens.", false);
        assert_eq!(en_post.relation, DependencyRelation::Triggers);
        assert_eq!(en_post.polarity, DependencyPolarity::Positive);
        assert!(en_post.activation_confidence >= 0.90);
        let after_comma = infer_dependency_semantics("提及了", "，随后法阵启动。", false);
        assert_eq!(after_comma.relation, DependencyRelation::References);
        assert!((after_comma.activation_confidence - 0.60).abs() < 1e-5);
    }

    #[test]
    fn codex_r1_p2_03_tight_verb_negation_and_unified_obsolescence_negation_guards() {
        let blood_moon = make_world_entry(
            "秘仪录",
            600,
            "血月仪式",
            &["血月仪式"],
            &[],
            "血月仪式会令黑夜染血。",
        );
        let ancient_god = make_world_entry(
            "秘仪录",
            601,
            "古神",
            &["古神"],
            &[],
            "沉眠于深渊之底的古神。",
        );
        let ancient_law = make_world_entry(
            "秘仪录",
            602,
            "古代法令",
            &["古代法令"],
            &[],
            "古王国颁行的核心法令。",
        );
        let old_king_law = make_world_entry(
            "秘仪录",
            603,
            "旧王法令",
            &["旧王法令"],
            &[],
            "旧王时代沿袭至今的法令。",
        );

        let sources: Vec<(i64, &str, &str)> = vec![
            (610, "寒铁剑", "此剑不触发【血月仪式】。"),
            (611, "沉霜剑", "此剑未触发【血月仪式】。"),
            (612, "镇渊剑", "此剑不引动【血月仪式】。"),
            (613, "寂灭剑", "此剑不令【古神】苏醒。"),
            (614, "静默剑", "此剑未使古神苏醒。"),
            (615, "噬血剑", "此剑不断触发【血月仪式】。"),
            (616, "法典注疏", "尚未废弃的【古代法令】必须严格遵循。"),
            (617, "枢密通告", "【旧王法令】尚未被取代，仍须依照执行。"),
            (618, "废止通告", "旧版【血月仪式】已废止。"),
            (619, "更替通告", "【旧王法令】已被取代。"),
        ];

        let mut source_entries = Vec::new();
        let mut source_unit_vecs = Vec::new();
        let mut all_aliases = Vec::new();
        for target in [&blood_moon, &ancient_god, &ancient_law, &old_king_law] {
            all_aliases.extend(extract_entry_entity_aliases(target, &[]).1);
        }
        for &(uid, name, text) in &sources {
            let entry = make_world_entry("秘仪录", uid, name, &[name], &[], text);
            let units = vec![make_unit("秘仪录", uid, "u00:core", name, text)];
            all_aliases.extend(extract_entry_entity_aliases(&entry, &units).1);
            source_entries.push(entry);
            source_unit_vecs.push(units);
        }

        let book_entries: Vec<(&WorldEntry, &[CompiledUnit])> = source_entries
            .iter()
            .zip(source_unit_vecs.iter())
            .map(|(entry, units)| (entry, units.as_slice()))
            .collect();
        let (edges, _) = resolve_dependency_edges_locally(&book_entries, &all_aliases);

        let find_edge = |src_uid: i64, dst_uid: i64| -> &CompiledDependencyEdge {
            edges
                .iter()
                .find(|e| e.source_uid == src_uid && e.target_uid == dst_uid)
                .unwrap_or_else(|| panic!("expected edge {src_uid} -> {dst_uid}, edges={edges:?}"))
        };

        // 1. Tight CJK verb-local negations -> Negated + suppressed in closure.
        let e_bu_trigger = find_edge(610, 600);
        assert_eq!(e_bu_trigger.relation, DependencyRelation::Triggers);
        assert_eq!(e_bu_trigger.polarity, DependencyPolarity::Negated);
        assert!(e_bu_trigger.is_suppressed_in_closure());
        assert!(!e_bu_trigger.is_auto_expandable_in_closure());

        let e_wei_trigger = find_edge(611, 600);
        assert_eq!(e_wei_trigger.relation, DependencyRelation::Triggers);
        assert_eq!(e_wei_trigger.polarity, DependencyPolarity::Negated);
        assert!(e_wei_trigger.is_suppressed_in_closure());
        assert!(!e_wei_trigger.is_auto_expandable_in_closure());

        let e_bu_induce = find_edge(612, 600);
        assert_eq!(e_bu_induce.relation, DependencyRelation::Triggers);
        assert_eq!(e_bu_induce.polarity, DependencyPolarity::Negated);
        assert!(e_bu_induce.is_suppressed_in_closure());
        assert!(!e_bu_induce.is_auto_expandable_in_closure());

        let e_bu_ling = find_edge(613, 601);
        assert_eq!(e_bu_ling.relation, DependencyRelation::Triggers);
        assert_eq!(e_bu_ling.polarity, DependencyPolarity::Negated);
        assert!(e_bu_ling.is_suppressed_in_closure());
        assert!(!e_bu_ling.is_auto_expandable_in_closure());

        let e_wei_shi = find_edge(614, 601);
        assert_eq!(e_wei_shi.relation, DependencyRelation::Triggers);
        assert_eq!(e_wei_shi.polarity, DependencyPolarity::Negated);
        assert!(e_wei_shi.is_suppressed_in_closure());
        assert!(!e_wei_shi.is_auto_expandable_in_closure());

        // 2. Non-negation compound ("不断触发") must NOT be falsely suppressed.
        let e_continuous = find_edge(615, 600);
        assert_eq!(e_continuous.relation, DependencyRelation::Triggers);
        assert_eq!(e_continuous.polarity, DependencyPolarity::Positive);
        assert!(!e_continuous.is_suppressed_in_closure());
        assert!(e_continuous.is_auto_expandable_in_closure());

        // 3. Negated obsolescence cues ("尚未废弃的", "尚未被取代") must NOT be marked obsolete.
        let e_not_deprecated = find_edge(616, 602);
        assert_ne!(
            e_not_deprecated.polarity,
            DependencyPolarity::DeprecatedOrSuperseded
        );
        assert!(!e_not_deprecated.is_suppressed_in_closure());

        let e_not_replaced = find_edge(617, 603);
        assert_ne!(
            e_not_replaced.polarity,
            DependencyPolarity::DeprecatedOrSuperseded
        );
        assert!(!e_not_replaced.is_suppressed_in_closure());

        // 4. Genuine obsolescence cues still resolve to DeprecatedOrSuperseded + suppressed.
        let e_abolished = find_edge(618, 600);
        assert_eq!(e_abolished.relation, DependencyRelation::Supersedes);
        assert_eq!(
            e_abolished.polarity,
            DependencyPolarity::DeprecatedOrSuperseded
        );
        assert!(e_abolished.is_suppressed_in_closure());

        let e_superseded = find_edge(619, 603);
        assert_eq!(e_superseded.relation, DependencyRelation::Supersedes);
        assert_eq!(
            e_superseded.polarity,
            DependencyPolarity::DeprecatedOrSuperseded
        );
        assert!(e_superseded.is_suppressed_in_closure());

        // 5. Direct semantic checks for false-positive guards, double/rhetorical/conditional
        //    negation, post-nominal negation, and unified CJK/EN obsolescence guards.
        for prefix in [
            "不得不触发",
            "无不触发",
            "未尝不触发",
            "莫不触发",
            "并非不触发",
            "不是不触发",
            "不会不触发",
            "绝非不触发",
            "何不触发",
            "岂不触发",
            "若不触发",
            "如不触发",
            "如果不触发",
        ] {
            let sem = infer_dependency_semantics(prefix, "。", true);
            assert_eq!(
                sem.polarity,
                DependencyPolarity::Uncertain,
                "expected Uncertain for prefix={prefix:?}, got {sem:?}"
            );
            assert!((sem.activation_confidence - UNCERTAIN_ACTIVATION_CONFIDENCE).abs() < 1e-5);
        }

        // Non-negation homographs and character names must stay Positive/Triggers.
        for prefix in [
            "此剑不断触发",
            "莫不凡触发",
            "古船沉没导致",
            "虚无唤醒",
            "无非触发",
        ] {
            let sem = infer_dependency_semantics(prefix, "。", true);
            assert_eq!(
                sem.polarity,
                DependencyPolarity::Positive,
                "expected Positive for prefix={prefix:?}, got {sem:?}"
            );
            assert_eq!(sem.relation, DependencyRelation::Triggers);
        }

        // "任何不触发" must NOT be confused with rhetorical "何不触发".
        let any_neg = infer_dependency_semantics("任何不触发", "的武器。", true);
        assert_eq!(any_neg.polarity, DependencyPolarity::Negated);

        // Causative & post-nominal negation variants.
        for (prefix, suffix) in [
            ("此剑不让", "苏醒。"),
            ("此剑未令", "苏醒。"),
            ("此剑没有使", "苏醒。"),
            ("", "不苏醒。"),
            ("", "未触发。"),
            ("This blade doesn't trigger ", "."),
            ("These blades don't activate ", "."),
            ("This blade won't awaken ", "."),
            ("This blade can't trigger ", "."),
            ("This blade doesn't make ", " awaken."),
            ("The ", " does not awaken."),
            ("The ", " never awakens."),
        ] {
            let sem = infer_dependency_semantics(prefix, suffix, true);
            assert_eq!(
                sem.polarity,
                DependencyPolarity::Negated,
                "expected Negated for prefix={prefix:?}, suffix={suffix:?}, got {sem:?}"
            );
        }

        // Negated obsolescence cues (CJK & EN) must NOT trigger DeprecatedOrSuperseded or Negated.
        for (prefix, suffix) in [
            ("尚未废弃的", "必须严格遵循。"),
            ("并未废弃的", "必须严格遵循。"),
            ("并非过时的", "仍可使用。"),
            ("未被废止的", "继续生效。"),
            ("", "尚未被取代。"),
            ("", "并未被取代。"),
            ("", "未被废止。"),
            ("", "不再被取代。"),
            ("", "没有被取代。"),
            ("The ", " is not deprecated."),
            ("The ", " is never obsolete."),
            ("The ", " is no longer obsolete."),
            ("The ", " is neither deprecated nor retired."),
            ("The ", " is un-deprecated."),
            ("The ", " has not been superseded."),
            ("Never deprecated ", " remains active."),
        ] {
            let sem = infer_dependency_semantics(prefix, suffix, true);
            assert_ne!(
                sem.polarity,
                DependencyPolarity::DeprecatedOrSuperseded,
                "must not mark deprecated for prefix={prefix:?}, suffix={suffix:?}, got {sem:?}"
            );
            assert_ne!(
                sem.polarity,
                DependencyPolarity::Negated,
                "must not mark negated for prefix={prefix:?}, suffix={suffix:?}, got {sem:?}"
            );
        }

        // Genuine obsolescence cues (CJK & EN) must still resolve to DeprecatedOrSuperseded.
        for (prefix, suffix) in [
            ("旧版", "已废止。"),
            ("此规则", "已被取代。"),
            ("此规则", "不再适用。"),
            ("此规则", "已废弃。"),
            ("Legacy ", " is deprecated."),
            ("Old rule ", " was replaced by new law."),
        ] {
            let sem = infer_dependency_semantics(prefix, suffix, true);
            assert_eq!(
                sem.polarity,
                DependencyPolarity::DeprecatedOrSuperseded,
                "expected DeprecatedOrSuperseded for prefix={prefix:?}, suffix={suffix:?}, got {sem:?}"
            );
            assert_eq!(sem.relation, DependencyRelation::Supersedes);
        }
    }
}
