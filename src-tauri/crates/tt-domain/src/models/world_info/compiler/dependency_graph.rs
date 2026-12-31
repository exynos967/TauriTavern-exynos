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
    DEPENDENCY_UNCERTAIN_MIN_CONFIDENCE, DependencyRelation, EdgeResolutionSource,
};
use crate::models::world_info::WorldEntry;

const EXACT_UNIQUE_EDGE_CONFIDENCE: f32 = 0.96;
const EXACT_AMBIGUOUS_EDGE_CONFIDENCE: f32 = 0.60;
const FUZZY_MATCH_MIN_SCORE: f32 = 0.74;
const FUZZY_MATCH_MIN_MARGIN: f32 = 0.08;
const FUZZY_CONFIDENCE_SCALE: f32 = 0.92;
const FUZZY_CONFIDENCE_CAP: f32 = 0.86;
const CONTEXT_SNIPPET_RADIUS_CHARS: usize = 40;
const MAX_MENTION_CJK_CHARS: usize = 24;
const MAX_MENTION_TOTAL_CHARS: usize = 48;
const MAX_ALIAS_TOTAL_CHARS: usize = 40;

/// Unresolved or candidate dependency mention extracted from a compiled unit.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CandidateDependencyMention {
    pub mention_raw: String,
    pub mention_norm: String,
    pub relation: DependencyRelation,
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

/// Extracts the canonical entity name and deduplicated normalized alias index for `entry`.
///
/// Sources are gathered in precedence order (`comment` -> `key` -> `secondary_key` ->
/// `inline_alias`) while filtering generic terms, non-specific keys, JS regex literals, and
/// ultra-short noise (`< 2` CJK chars or `< 4` ASCII chars).
pub fn extract_entry_entity_aliases(entry: &WorldEntry) -> (String, Vec<CompiledEntityAlias>) {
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

    let mut seen_norms = HashSet::<String>::new();
    let mut aliases = Vec::<CompiledEntityAlias>::new();

    let mut try_push = |raw: &str, source: &str| {
        let cleaned_raw = strip_outer_brackets_and_quotes(raw);
        let norm = normalize_entity_token(cleaned_raw);
        if !is_valid_entity_alias(cleaned_raw, &norm) {
            return;
        }
        if seen_norms.insert(norm.clone()) {
            aliases.push(CompiledEntityAlias {
                book_name: entry.book_name.clone(),
                uid: entry.uid,
                canonical_name: canonical_name.clone(),
                alias_raw: cleaned_raw.to_string(),
                alias_norm: norm,
                alias_source: source.to_string(),
            });
        }
    };

    // 1. Entry comment
    if !cleaned_comment.is_empty() {
        try_push(&cleaned_comment, "comment");
    }

    // 2. Primary keys (split compound CJK lists)
    for raw_key in &entry.keys {
        for seg in split_compound_world_key(raw_key) {
            try_push(seg, "key");
        }
    }

    // 3. Secondary keys (split compound CJK lists)
    for raw_key in &entry.secondary_keys {
        for seg in split_compound_world_key(raw_key) {
            try_push(seg, "secondary_key");
        }
    }

    // 4. Inline alias declarations in comment and content
    for candidate in extract_inline_alias_candidates(&entry.comment) {
        try_push(&candidate, "inline_alias");
    }
    for candidate in extract_inline_alias_candidates(&entry.content) {
        try_push(&candidate, "inline_alias");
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
    "唤醒", "触发", "激活", "引起", "引发", "导致", "开启", "解封", "苏醒", "进入", "陷入", "转为",
];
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
];
const REQUIRES_VERBS_EN: &[&str] = &["must perform", "requires", "require"];

const REFERENCES_VERBS_CJK: &[&str] = &["详见", "参见", "依照", "依据", "遵循", "参考", "见", "按"];
const REFERENCES_VERBS_EN: &[&str] = &["refer to", "see", "per"];

const SUPERSEDES_VERBS_CJK: &[&str] = &["取代", "覆盖", "替换", "废止"];
const SUPERSEDES_VERBS_EN: &[&str] = &["supersedes", "overrides", "replaces"];

fn infer_relation_from_prefix(prefix: &str) -> DependencyRelation {
    let clause = prefix
        .rsplit(['，', ',', '。', '；', ';', '！', '!', '？', '?', '\n'])
        .next()
        .unwrap_or(prefix);
    let trimmed = clause.trim_end();
    if trimmed.is_empty() {
        return DependencyRelation::References;
    }

    // Take the tail (~18 chars) of the current clause directly preceding the opening bracket.
    let tail_start = trimmed
        .char_indices()
        .rev()
        .nth(17)
        .map(|(i, _)| i)
        .unwrap_or(0);
    let tail = &trimmed[tail_start..];
    let tail_lower = tail.to_ascii_lowercase();

    let mut best: Option<(usize, DependencyRelation)> = None;
    let mut consider = |pos: usize, rel: DependencyRelation| {
        if best.is_none_or(|(best_pos, _)| pos >= best_pos) {
            best = Some((pos, rel));
        }
    };

    for &verb in TRIGGERS_VERBS_CJK {
        if let Some(pos) = tail.rfind(verb) {
            consider(pos, DependencyRelation::Triggers);
        }
    }
    for &verb in TRIGGERS_VERBS_EN {
        if let Some(pos) = find_last_ascii_word(&tail_lower, verb) {
            consider(pos, DependencyRelation::Triggers);
        }
    }
    for &verb in REQUIRES_VERBS_CJK {
        if let Some(pos) = tail.rfind(verb) {
            consider(pos, DependencyRelation::Requires);
        }
    }
    for &verb in REQUIRES_VERBS_EN {
        if let Some(pos) = find_last_ascii_word(&tail_lower, verb) {
            consider(pos, DependencyRelation::Requires);
        }
    }
    for &verb in SUPERSEDES_VERBS_CJK {
        if let Some(pos) = tail.rfind(verb) {
            consider(pos, DependencyRelation::Supersedes);
        }
    }
    for &verb in SUPERSEDES_VERBS_EN {
        if let Some(pos) = find_last_ascii_word(&tail_lower, verb) {
            consider(pos, DependencyRelation::Supersedes);
        }
    }
    for &verb in REFERENCES_VERBS_CJK {
        if let Some(pos) = tail.rfind(verb) {
            consider(pos, DependencyRelation::References);
        }
    }
    for &verb in REFERENCES_VERBS_EN {
        if let Some(pos) = find_last_ascii_word(&tail_lower, verb) {
            consider(pos, DependencyRelation::References);
        }
    }

    best.map(|(_, rel)| rel)
        .unwrap_or(DependencyRelation::References)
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

fn extract_post_verb_target_phrase(rest: &str) -> (&str, usize) {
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
                return (
                    trim_concise_mention_phrase(&target_rest[..raw_end]),
                    target_rel + raw_end,
                );
            }
        }
        return (strip_outer_brackets_and_quotes(inner), bracket_len);
    }
    let raw_end = scan_raw_phrase_end(rest);
    (trim_concise_mention_phrase(&rest[..raw_end]), raw_end)
}

fn extract_delimited_mentions_from_text(
    text: &str,
    unit_id: &str,
    self_alias_norms: &HashSet<String>,
    seen: &mut HashSet<(String, String, DependencyRelation)>,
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
                let relation = infer_relation_from_prefix(&text[..open_pos]);
                let dedup_key = (unit_id.to_string(), norm.clone(), relation);
                if seen.insert(dedup_key) {
                    out.push(CandidateDependencyMention {
                        mention_raw: phrase.to_string(),
                        mention_norm: norm,
                        relation,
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
            let relation = infer_relation_from_prefix(&text[..open_pos]);
            let dedup_key = (unit_id.to_string(), norm.clone(), relation);
            if seen.insert(dedup_key) {
                out.push(CandidateDependencyMention {
                    mention_raw: cleaned.to_string(),
                    mention_norm: norm,
                    relation,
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
                .is_some_and(|ch| !matches!(ch, '下' | '住' | '压' | '键' | '钮' | '摩' | '着'));
            prev_ok && next_ok
        }
        _ => true,
    }
}

fn extract_post_verb_mentions_from_text(
    text: &str,
    unit_id: &str,
    self_alias_norms: &HashSet<String>,
    seen: &mut HashSet<(String, String, DependencyRelation)>,
    out: &mut Vec<CandidateDependencyMention>,
) {
    let cjk_verbs: &[(&[&str], DependencyRelation)] = &[
        (TRIGGERS_VERBS_CJK, DependencyRelation::Triggers),
        (REQUIRES_VERBS_CJK, DependencyRelation::Requires),
        (REFERENCES_VERBS_CJK, DependencyRelation::References),
    ];

    for &(verbs, relation) in cjk_verbs {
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
                if rest.is_empty() || starts_with_any_clause_verb(rest) {
                    continue;
                }

                let (phrase, rel_end) = extract_post_verb_target_phrase(rest);
                let phrase_end = phrase_start + rel_end;

                let norm = normalize_entity_token(phrase);
                if !is_valid_mention_phrase(phrase, &norm, self_alias_norms) {
                    continue;
                }
                let dedup_key = (unit_id.to_string(), norm.clone(), relation);
                if seen.insert(dedup_key) {
                    out.push(CandidateDependencyMention {
                        mention_raw: phrase.to_string(),
                        mention_norm: norm,
                        relation,
                        source_unit_id: unit_id.to_string(),
                        context_snippet: extract_context_snippet(text, verb_pos, phrase_end),
                    });
                }
            }
        }
    }

    // English post-verb causal/reference patterns (case-insensitive with ASCII word boundaries).
    let text_lower = text.to_ascii_lowercase();
    let en_verbs: &[(&[&str], DependencyRelation)] = &[
        (TRIGGERS_VERBS_EN, DependencyRelation::Triggers),
        (REQUIRES_VERBS_EN, DependencyRelation::Requires),
        (REFERENCES_VERBS_EN, DependencyRelation::References),
    ];

    for &(verbs, relation) in en_verbs {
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

                let (phrase, rel_end) = extract_post_verb_target_phrase(rest);
                let phrase_end = phrase_start + rel_end;

                let norm = normalize_entity_token(phrase);
                if !is_valid_mention_phrase(phrase, &norm, self_alias_norms) {
                    continue;
                }
                let dedup_key = (unit_id.to_string(), norm.clone(), relation);
                if seen.insert(dedup_key) {
                    out.push(CandidateDependencyMention {
                        mention_raw: phrase.to_string(),
                        mention_norm: norm,
                        relation,
                        source_unit_id: unit_id.to_string(),
                        context_snippet: extract_context_snippet(text, verb_pos, phrase_end),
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
/// Deduplicates results by `(source_unit_id, mention_norm, relation)` and skips self-mentions
/// present in `self_alias_norms`.
pub fn extract_candidate_dependency_mentions(
    units: &[CompiledUnit],
    self_alias_norms: &HashSet<String>,
) -> Vec<CandidateDependencyMention> {
    let mut seen = HashSet::<(String, String, DependencyRelation)>::new();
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

struct CorpusAliasEntry {
    alias_norm: String,
    targets: BTreeMap<(String, i64), Vec<String>>,
}

struct DirectScanIndex {
    entries: Vec<CorpusAliasEntry>,
    cjk_prefix_buckets: HashMap<(char, char), Vec<usize>>,
    ascii_entries: Vec<usize>,
}

impl DirectScanIndex {
    fn build(exact_index: &HashMap<String, BTreeMap<(String, i64), Vec<String>>>) -> Self {
        let mut entries = Vec::new();
        let mut cjk_prefix_buckets = HashMap::<(char, char), Vec<usize>>::new();
        let mut ascii_entries = Vec::new();

        for (alias_norm, targets) in exact_index {
            if !meets_min_entity_length(alias_norm) || is_generic_everyday_term(alias_norm) {
                continue;
            }
            let cjk_count = alias_norm.chars().filter(|&c| is_cjk_char(c)).count();
            let is_cjk = cjk_count >= 2;
            let idx = entries.len();
            entries.push(CorpusAliasEntry {
                alias_norm: alias_norm.clone(),
                targets: targets.clone(),
            });
            if is_cjk {
                let mut chars = alias_norm.chars();
                if let (Some(c0), Some(c1)) = (chars.next(), chars.next()) {
                    cjk_prefix_buckets.entry((c0, c1)).or_default().push(idx);
                }
            } else {
                ascii_entries.push(idx);
            }
        }

        Self {
            entries,
            cjk_prefix_buckets,
            ascii_entries,
        }
    }

    fn scan_unit_text(&self, unit_text: &str, unit_norm: &str) -> Vec<usize> {
        let mut matched_indices = HashSet::<usize>::new();

        // 1. Fast prefix-bucket scan for CJK aliases over whitespace-collapsed `unit_norm`.
        let norm_chars: Vec<(usize, char)> = unit_norm.char_indices().collect();
        for pos in 0..norm_chars.len().saturating_sub(1) {
            let key = (norm_chars[pos].1, norm_chars[pos + 1].1);
            if let Some(bucket) = self.cjk_prefix_buckets.get(&key) {
                let slice = &unit_norm[norm_chars[pos].0..];
                for &idx in bucket {
                    if !matched_indices.contains(&idx)
                        && slice.starts_with(&self.entries[idx].alias_norm)
                    {
                        matched_indices.insert(idx);
                    }
                }
            }
        }

        // 2. Boundary-aware scan for pure-ASCII aliases over whitespace-normalized lowercased text.
        if !self.ascii_entries.is_empty() {
            let lower_text = unit_text
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
                .to_ascii_lowercase();
            for &idx in &self.ascii_entries {
                let entry = &self.entries[idx];
                let raw_found = entry.targets.values().flatten().any(|raw| {
                    let needle = raw
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .to_ascii_lowercase();
                    !needle.is_empty() && find_last_ascii_word(&lower_text, &needle).is_some()
                });
                if raw_found {
                    matched_indices.insert(idx);
                }
            }
        }

        let mut out: Vec<usize> = matched_indices.into_iter().collect();
        out.sort_unstable();
        out
    }
}

/// Resolves semantic dependency edges deterministically across `book_entries` using `all_aliases`,
/// returning `(resolved_edges, unresolved_mentions)`.
///
/// Resolution tiers:
/// 1. Exact/Normalized alias match (`ExactAlias` / `NormalizedAlias`, `0.96` unique, `0.60` ambiguous),
///    applied to extracted mentions AND direct unbracketed unit-text scanning.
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
    let mut self_aliases_by_entry = HashMap::<(String, i64), HashSet<String>>::new();
    let mut exact_index = HashMap::<String, BTreeMap<(String, i64), Vec<String>>>::new();
    let mut fuzzy_targets_map = BTreeMap::<(String, i64), Vec<String>>::new();

    for alias in all_aliases {
        if alias.book_name.is_empty() || alias.alias_norm.is_empty() {
            continue;
        }
        let target_key = (alias.book_name.clone(), alias.uid);
        self_aliases_by_entry
            .entry(target_key.clone())
            .or_default()
            .insert(alias.alias_norm.clone());

        let raw_list = exact_index
            .entry(alias.alias_norm.clone())
            .or_default()
            .entry(target_key.clone())
            .or_default();
        if !raw_list.contains(&alias.alias_raw) {
            raw_list.push(alias.alias_raw.clone());
        }

        if alias.alias_norm.chars().filter(|&c| is_cjk_char(c)).count() >= 2 {
            let norm_list = fuzzy_targets_map.entry(target_key).or_default();
            if !norm_list.contains(&alias.alias_norm) {
                norm_list.push(alias.alias_norm.clone());
            }
        }
    }

    // Ensure every source entry's own aliases are always present in `self_aliases_by_entry` so
    // self-referential edges are never emitted even when `all_aliases` is partial.
    for &(entry, _) in book_entries {
        let entry_key = (entry.book_name.clone(), entry.uid);
        let self_set = self_aliases_by_entry.entry(entry_key).or_default();
        if self_set.is_empty() {
            let (_, extracted) = extract_entry_entity_aliases(entry);
            for alias in extracted {
                self_set.insert(alias.alias_norm);
            }
        }
    }

    let fuzzy_targets: Vec<((String, i64), Vec<String>)> = fuzzy_targets_map.into_iter().collect();
    let direct_scan_index = DirectScanIndex::build(&exact_index);

    type EdgeDedupKey = (String, i64, String, String, i64, DependencyRelation);
    type UnitTargetKey = (String, i64, String, String, i64);
    let mut edge_map = HashMap::<EdgeDedupKey, CompiledDependencyEdge>::new();
    let mut resolved_unit_targets = HashMap::<UnitTargetKey, (f32, DependencyRelation)>::new();
    let mut unresolved_mentions = Vec::<(String, i64, CandidateDependencyMention)>::new();

    fn record_edge(
        edge_map: &mut HashMap<EdgeDedupKey, CompiledDependencyEdge>,
        resolved_unit_targets: &mut HashMap<UnitTargetKey, (f32, DependencyRelation)>,
        edge: CompiledDependencyEdge,
    ) {
        let unit_target_key = (
            edge.source_book.clone(),
            edge.source_uid,
            edge.source_unit_id.clone(),
            edge.target_book.clone(),
            edge.target_uid,
        );
        resolved_unit_targets
            .entry(unit_target_key)
            .and_modify(|(best_conf, best_rel)| {
                if edge.confidence > *best_conf {
                    *best_conf = edge.confidence;
                    *best_rel = edge.relation;
                }
            })
            .or_insert((edge.confidence, edge.relation));
        let key = (
            edge.source_book.clone(),
            edge.source_uid,
            edge.source_unit_id.clone(),
            edge.target_book.clone(),
            edge.target_uid,
            edge.relation,
        );
        edge_map
            .entry(key)
            .and_modify(|existing| {
                let better = edge.confidence > existing.confidence
                    || (edge.confidence == existing.confidence
                        && resolution_source_rank(edge.resolution_source)
                            > resolution_source_rank(existing.resolution_source));
                if better {
                    *existing = edge.clone();
                }
            })
            .or_insert(edge);
    }

    // Lexical-scope precedence (like a real compiler): when resolving a mention inside
    // `source_book`, prefer non-self definitions in `source_book` itself so an unrelated
    // homonym in another book never degrades a unique same-book dependency to ambiguous 0.60.
    // Only fall back to cross-book targets when `source_book` defines no matching target.
    fn select_scoped_targets<'a>(
        source_book: &str,
        non_self_targets: Vec<(&'a (String, i64), &'a Vec<String>)>,
    ) -> Vec<(&'a (String, i64), &'a Vec<String>)> {
        let same_book: Vec<_> = non_self_targets
            .iter()
            .copied()
            .filter(|((t_book, _), _)| t_book == source_book)
            .collect();
        if !same_book.is_empty() {
            same_book
        } else {
            non_self_targets
        }
    }

    for &(entry, units) in book_entries {
        if units.is_empty() {
            continue;
        }
        let source_key = (entry.book_name.clone(), entry.uid);
        let self_aliases = self_aliases_by_entry
            .get(&source_key)
            .cloned()
            .unwrap_or_default();

        // Phase 1 & 2: Resolve structured & post-verb candidate mentions.
        let mentions = extract_candidate_dependency_mentions(units, &self_aliases);
        for mention in mentions {
            // Tier 1: Exact / Normalized alias lookup (same-book lexical scope first).
            if let Some(target_map) = exact_index.get(&mention.mention_norm) {
                let non_self_targets = select_scoped_targets(
                    &entry.book_name,
                    target_map
                        .iter()
                        .filter(|((t_book, t_uid), _)| {
                            !(t_book == &entry.book_name && *t_uid == entry.uid)
                        })
                        .collect(),
                );

                if !non_self_targets.is_empty() {
                    let confidence = if non_self_targets.len() == 1 {
                        EXACT_UNIQUE_EDGE_CONFIDENCE
                    } else {
                        EXACT_AMBIGUOUS_EDGE_CONFIDENCE
                    };
                    let mention_raw_clean = strip_outer_brackets_and_quotes(&mention.mention_raw);
                    for ((target_book, target_uid), raws) in non_self_targets {
                        let raw_matched = raws
                            .iter()
                            .any(|r| strip_outer_brackets_and_quotes(r) == mention_raw_clean);
                        let resolution_source = if raw_matched {
                            EdgeResolutionSource::ExactAlias
                        } else {
                            EdgeResolutionSource::NormalizedAlias
                        };
                        record_edge(
                            &mut edge_map,
                            &mut resolved_unit_targets,
                            CompiledDependencyEdge {
                                source_book: entry.book_name.clone(),
                                source_uid: entry.uid,
                                source_unit_id: mention.source_unit_id.clone(),
                                target_book: target_book.clone(),
                                target_uid: *target_uid,
                                relation: mention.relation,
                                confidence,
                                resolution_source,
                                matched_mention: mention.mention_raw.clone(),
                            },
                        );
                    }
                    continue;
                }
            }

            // Tier 2: Fuzzy CJK variant matching (same-book scope first, then cross-book fallback,
            // requiring unambiguous top-1 with clear margin over top-2 within that scope).
            let find_fuzzy_winner = |same_book_only: bool| -> Option<(&(String, i64), f32)> {
                let mut top1_score = 0.0_f32;
                let mut top1_target: Option<&(String, i64)> = None;
                let mut top2_score = 0.0_f32;

                for (target_key, alias_norms) in &fuzzy_targets {
                    if target_key.0 == entry.book_name && target_key.1 == entry.uid {
                        continue;
                    }
                    if same_book_only && target_key.0 != entry.book_name {
                        continue;
                    }
                    if !same_book_only && target_key.0 == entry.book_name {
                        continue;
                    }
                    let mut best_for_target = 0.0_f32;
                    for target_norm in alias_norms {
                        let score = cjk_variant_similarity(&mention.mention_norm, target_norm);
                        if score > best_for_target {
                            best_for_target = score;
                        }
                    }
                    if best_for_target > top1_score {
                        top2_score = top1_score;
                        top1_score = best_for_target;
                        top1_target = Some(target_key);
                    } else if best_for_target > top2_score {
                        top2_score = best_for_target;
                    }
                }

                if let Some(target_key) = top1_target
                    && top1_score >= FUZZY_MATCH_MIN_SCORE
                    && (top1_score - top2_score) >= FUZZY_MATCH_MIN_MARGIN
                {
                    Some((target_key, top1_score))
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

            if let Some(((target_book, target_uid), top1_score)) = fuzzy_winner {
                let confidence = (top1_score * FUZZY_CONFIDENCE_SCALE).min(FUZZY_CONFIDENCE_CAP);
                record_edge(
                    &mut edge_map,
                    &mut resolved_unit_targets,
                    CompiledDependencyEdge {
                        source_book: entry.book_name.clone(),
                        source_uid: entry.uid,
                        source_unit_id: mention.source_unit_id.clone(),
                        target_book: target_book.clone(),
                        target_uid: *target_uid,
                        relation: mention.relation,
                        confidence,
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
        // immediately preceded by a causal verb (e.g. "与赤月血脉共鸣") still resolve deterministically.
        for unit in units {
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
            let unit_norm = normalize_entity_token(&unit_text);
            if unit_norm.is_empty() {
                continue;
            }

            for corpus_idx in direct_scan_index.scan_unit_text(&unit_text, &unit_norm) {
                let alias_entry = &direct_scan_index.entries[corpus_idx];
                if self_aliases.contains(&alias_entry.alias_norm) {
                    continue;
                }

                let non_self_targets = select_scoped_targets(
                    &entry.book_name,
                    alias_entry
                        .targets
                        .iter()
                        .filter(|((t_book, t_uid), _)| {
                            !(t_book == &entry.book_name && *t_uid == entry.uid)
                        })
                        .collect(),
                );
                if non_self_targets.is_empty() {
                    continue;
                }

                let confidence = if non_self_targets.len() == 1 {
                    EXACT_UNIQUE_EDGE_CONFIDENCE
                } else {
                    EXACT_AMBIGUOUS_EDGE_CONFIDENCE
                };

                for ((target_book, target_uid), raws) in non_self_targets {
                    let unit_target_key = (
                        entry.book_name.clone(),
                        entry.uid,
                        unit.unit_id.clone(),
                        target_book.clone(),
                        *target_uid,
                    );
                    // Skip adding a weaker or equal generic `References` edge if mention resolution
                    // already established an edge of equal or higher confidence. When direct scan
                    // finds a strictly stronger exact/normalized alias (e.g., full "血脉觉醒检定"
                    // at 0.96 upgrading a suffix-trimmed fuzzy mention "血脉觉醒" at 0.713),
                    // upgrade the existing relation in place so no stale low-confidence edge remains.
                    let existing_relation = match resolved_unit_targets.get(&unit_target_key) {
                        Some(&(prev_conf, _prev_rel)) if prev_conf >= confidence => continue,
                        Some(&(_, prev_rel)) => Some(prev_rel),
                        None => None,
                    };
                    let exact_raw = raws
                        .iter()
                        .find(|raw| !raw.is_empty() && unit_text.contains(raw.as_str()));
                    let (resolution_source, matched_mention) = match exact_raw {
                        Some(raw) => (EdgeResolutionSource::ExactAlias, raw.clone()),
                        None => (
                            EdgeResolutionSource::NormalizedAlias,
                            raws.first()
                                .cloned()
                                .unwrap_or_else(|| alias_entry.alias_norm.clone()),
                        ),
                    };
                    let relation = existing_relation.unwrap_or(DependencyRelation::References);
                    record_edge(
                        &mut edge_map,
                        &mut resolved_unit_targets,
                        CompiledDependencyEdge {
                            source_book: entry.book_name.clone(),
                            source_uid: entry.uid,
                            source_unit_id: unit.unit_id.clone(),
                            target_book: target_book.clone(),
                            target_uid: *target_uid,
                            relation,
                            confidence,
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
            .then_with(|| a.target_book.cmp(&b.target_book))
            .then_with(|| a.target_uid.cmp(&b.target_uid))
            .then_with(|| a.relation.as_str().cmp(b.relation.as_str()))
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

        let (canonical, aliases) = extract_entry_entity_aliases(&entry);
        assert_eq!(canonical, "月蚀仪式");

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
            let (_, aliases) = extract_entry_entity_aliases(entry);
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
        assert_eq!(
            exact_edge.resolution_source,
            EdgeResolutionSource::ExactAlias
        );
        assert!((exact_edge.confidence - 0.96).abs() < 1e-5);

        // 2. "月蚀 仪式" -> NormalizedAlias (0.96)
        let spaced_edge = edges
            .iter()
            .find(|e| e.source_uid == 11 && e.target_uid == 1)
            .expect("normalized alias edge expected");
        assert_eq!(spaced_edge.relation, DependencyRelation::Triggers);
        assert_eq!(
            spaced_edge.resolution_source,
            EdgeResolutionSource::NormalizedAlias
        );
        assert!((spaced_edge.confidence - 0.96).abs() < 1e-5);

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

        // 4. Direct unbracketed mention "与赤月血脉共鸣" resolves deterministically to target #2.
        let direct_edge = edges
            .iter()
            .find(|e| e.source_uid == 13 && e.target_uid == 2)
            .expect("direct unbracketed scan edge for 赤月血脉 expected");
        assert_eq!(direct_edge.relation, DependencyRelation::References);
        assert_eq!(
            direct_edge.resolution_source,
            EdgeResolutionSource::ExactAlias
        );
        assert!((direct_edge.confidence - 0.96).abs() < 1e-5);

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
        all_aliases.extend(extract_entry_entity_aliases(&target).1);
        all_aliases.extend(extract_entry_entity_aliases(&source).1);

        let (edges, unresolved) =
            resolve_dependency_edges_locally(&[(&source, &source_units)], &all_aliases);

        let edge = edges
            .iter()
            .find(|e| e.source_uid == 2 && e.target_uid == 1)
            .expect("inline alias edge expected");
        assert_eq!(edge.resolution_source, EdgeResolutionSource::ExactAlias);
        assert!((edge.confidence - 0.96).abs() < 1e-5);
        assert_eq!(edge.relation, DependencyRelation::Triggers);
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
        all_aliases.extend(extract_entry_entity_aliases(&t1).1);
        all_aliases.extend(extract_entry_entity_aliases(&t2).1);
        all_aliases.extend(extract_entry_entity_aliases(&src_cross).1);
        all_aliases.extend(extract_entry_entity_aliases(&src_local).1);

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
        all_aliases.extend(extract_entry_entity_aliases(&bloodline).1);
        all_aliases.extend(extract_entry_entity_aliases(&check).1);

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
        assert_eq!(matching[0].matched_mention, "血脉觉醒检定");
    }
}
