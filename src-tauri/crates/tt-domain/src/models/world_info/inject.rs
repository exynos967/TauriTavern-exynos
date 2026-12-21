use std::collections::HashSet;

use fancy_regex::RegexBuilder;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::WorldEntry;

/// Relative insertion anchor for `target` and `regex` `@INJECT` modes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorldInfoInjectAnchor {
    Before,
    #[default]
    After,
}

/// Canonical message role used for `@INJECT` targeting and inserted message creation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WorldInfoInjectRole {
    #[default]
    System,
    User,
    Assistant,
}

impl WorldInfoInjectRole {
    pub fn from_entry_role(role: i32) -> Self {
        match role {
            1 => Self::User,
            2 => Self::Assistant,
            _ => Self::System,
        }
    }

    pub fn parse_str(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "system" | "sys" | "0" => Some(Self::System),
            "user" | "human" | "1" => Some(Self::User),
            "assistant" | "model" | "char" | "ai" | "2" => Some(Self::Assistant),
            _ => None,
        }
    }
}

/// The three ST-Prompt-Template WorldInfo `@INJECT` placement modes, ordered strictly by priority:
/// `Pos` (0) > `Target` (1) > `Regex` (2).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "camelCase")]
pub enum WorldInfoInjectMode {
    /// Absolute or negative message position (`0` = start, `-1` = end).
    Pos { index: i32 },
    /// Relative to the `index`-th message matching `target_role` (`-1` = latest).
    Target {
        target_role: WorldInfoInjectRole,
        index: i32,
        anchor: WorldInfoInjectAnchor,
    },
    /// Relative to the message whose text matches `pattern` (`index = -1` = latest match).
    Regex {
        pattern: String,
        case_insensitive: bool,
        index: i32,
        anchor: WorldInfoInjectAnchor,
    },
}

impl WorldInfoInjectMode {
    /// Priority rank enforcing strict `pos > target > regex` application order.
    pub const fn priority_rank(&self) -> u8 {
        match self {
            Self::Pos { .. } => 0,
            Self::Target { .. } => 1,
            Self::Regex { .. } => 2,
        }
    }
}

/// Parsed WorldInfo `@INJECT` or `[GENERATE:BEFORE/AFTER]` injection specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorldInfoInjectSpec {
    pub canonical_ref: String,
    pub book_name: String,
    pub uid: i64,
    pub comment: String,
    pub order: i64,
    pub book_index: usize,
    pub role: WorldInfoInjectRole,
    pub mode: WorldInfoInjectMode,
    pub content: String,
}

/// Lightweight message summary passed into `resolve_world_info_inject_index`.
#[derive(Debug, Clone, Copy)]
pub struct InjectTargetMessage<'a> {
    pub role: WorldInfoInjectRole,
    pub text: &'a str,
}

/// Parses `@INJECT` (3-mode) or `[GENERATE:BEFORE]` / `[GENERATE:AFTER]` directives from a
/// WorldInfo entry's `comment` title.
pub fn parse_world_info_inject_spec(
    entry: &WorldEntry,
    book_index: usize,
) -> Option<WorldInfoInjectSpec> {
    let comment = entry.comment.trim();
    if comment.is_empty() {
        return None;
    }
    let upper = comment.to_ascii_uppercase();

    // Shortcut tags: `[GENERATE:BEFORE]` / `[GENERATE:AFTER]`.
    if upper.contains("[GENERATE:BEFORE]") {
        return Some(WorldInfoInjectSpec {
            canonical_ref: entry.canonical_ref(),
            book_name: entry.book_name.clone(),
            uid: entry.uid,
            comment: entry.comment.clone(),
            order: entry.display_order,
            book_index,
            role: WorldInfoInjectRole::from_entry_role(entry.role),
            mode: WorldInfoInjectMode::Pos { index: 0 },
            content: entry.content.clone(),
        });
    }
    if upper.contains("[GENERATE:AFTER]") {
        return Some(WorldInfoInjectSpec {
            canonical_ref: entry.canonical_ref(),
            book_name: entry.book_name.clone(),
            uid: entry.uid,
            comment: entry.comment.clone(),
            order: entry.display_order,
            book_index,
            role: WorldInfoInjectRole::from_entry_role(entry.role),
            mode: WorldInfoInjectMode::Pos { index: -1 },
            content: entry.content.clone(),
        });
    }

    // Locate `@INJECT` or `@@inject` anywhere in the entry title.
    let attr_str = extract_inject_attr_segment(comment)?;
    let attrs = parse_key_value_attrs(attr_str);

    let mut role = WorldInfoInjectRole::from_entry_role(entry.role);
    let mut pos: Option<i32> = None;
    let mut target_role: Option<WorldInfoInjectRole> = None;
    let mut index: Option<i32> = None;
    let mut anchor = WorldInfoInjectAnchor::After;
    let mut regex_pattern: Option<(String, bool)> = None;
    let mut order_override: Option<i64> = None;

    for (raw_key, raw_val) in attrs {
        match raw_key.as_str() {
            "role" => {
                if let Some(parsed) = WorldInfoInjectRole::parse_str(&raw_val) {
                    role = parsed;
                }
            }
            "pos" | "position" => {
                if let Ok(parsed) = raw_val.parse::<i32>() {
                    pos = Some(parsed);
                } else if raw_val.eq_ignore_ascii_case("before")
                    || raw_val.eq_ignore_ascii_case("start")
                {
                    pos = Some(0);
                } else if raw_val.eq_ignore_ascii_case("after")
                    || raw_val.eq_ignore_ascii_case("end")
                {
                    pos = Some(-1);
                }
            }
            "target" => {
                target_role = WorldInfoInjectRole::parse_str(&raw_val);
            }
            "index" | "idx" => {
                if let Ok(parsed) = raw_val.parse::<i32>() {
                    index = Some(parsed);
                }
            }
            "at" | "anchor" => match raw_val.to_ascii_lowercase().as_str() {
                "before" | "pre" => anchor = WorldInfoInjectAnchor::Before,
                "after" | "post" => anchor = WorldInfoInjectAnchor::After,
                _ => {}
            },
            "regex" | "pattern" | "match" => {
                if !raw_val.is_empty() {
                    regex_pattern = Some(parse_regex_literal(&raw_val));
                }
            }
            "order" | "priority" => {
                if let Ok(parsed) = raw_val.parse::<i64>() {
                    order_override = Some(parsed);
                }
            }
            _ => {}
        }
    }

    // Strict mode precedence: `pos` > `target` > `regex`.
    let mode = if let Some(p) = pos {
        WorldInfoInjectMode::Pos { index: p }
    } else if let Some(target_role) = target_role {
        WorldInfoInjectMode::Target {
            target_role,
            index: index.unwrap_or(-1),
            anchor,
        }
    } else if let Some((pattern, case_insensitive)) = regex_pattern {
        WorldInfoInjectMode::Regex {
            pattern,
            case_insensitive,
            index: index.unwrap_or(-1),
            anchor,
        }
    } else {
        return None;
    };

    Some(WorldInfoInjectSpec {
        canonical_ref: entry.canonical_ref(),
        book_name: entry.book_name.clone(),
        uid: entry.uid,
        comment: entry.comment.clone(),
        order: order_override.unwrap_or(entry.display_order),
        book_index,
        role,
        mode,
        content: entry.content.clone(),
    })
}

/// Collects and orders eligible WorldInfo `@INJECT` and `[GENERATE:BEFORE/AFTER]` specs across
/// active books, applying deterministic trigger probability and sorting strictly by:
/// `mode_priority (pos < target < regex)`, then `order` ascending, then `(book_index, uid)`.
///
/// Only disabled entries (`entry.disabled == true`) are scanned for `@INJECT` (matching
/// ST-Prompt-Template convention so normal WorldInfo activation never double-injects them).
/// Entries with `[GENERATE:BEFORE]` / `[GENERATE:AFTER]` are accepted on disabled entries and
/// also on enabled entries not already present in `already_activated_refs`.
pub fn collect_world_info_injects(
    entries_by_book: &[(&str, &[WorldEntry])],
    deterministic_seed: u64,
    already_activated_refs: &HashSet<String>,
) -> Vec<WorldInfoInjectSpec> {
    let mut specs = Vec::new();
    let mut seen_refs = HashSet::new();

    for (book_index, (_book_name, entries)) in entries_by_book.iter().enumerate() {
        for entry in *entries {
            let canonical_ref = entry.canonical_ref();
            if already_activated_refs.contains(&canonical_ref) || !seen_refs.insert(canonical_ref) {
                continue;
            }
            let comment_upper = entry.comment.to_ascii_uppercase();
            let is_generate_shortcut = comment_upper.contains("[GENERATE:BEFORE]")
                || comment_upper.contains("[GENERATE:AFTER]");
            if !entry.disabled && !is_generate_shortcut {
                continue;
            }
            let Some(spec) = parse_world_info_inject_spec(entry, book_index) else {
                continue;
            };
            if !passes_inject_probability(entry, deterministic_seed) {
                continue;
            }
            specs.push(spec);
        }
    }

    specs.sort_by(|a, b| {
        a.mode
            .priority_rank()
            .cmp(&b.mode.priority_rank())
            .then_with(|| a.order.cmp(&b.order))
            .then_with(|| a.book_index.cmp(&b.book_index))
            .then_with(|| a.uid.cmp(&b.uid))
    });

    specs
}

/// Resolves the target insertion index (`0..=messages.len()`) for a parsed `WorldInfoInjectMode`.
pub fn resolve_world_info_inject_index(
    mode: &WorldInfoInjectMode,
    messages: &[InjectTargetMessage<'_>],
) -> Option<usize> {
    let len = messages.len();
    match mode {
        WorldInfoInjectMode::Pos { index } => {
            if *index >= 0 {
                Some((*index as usize).min(len))
            } else {
                // `-1` appends at `len`, `-2` inserts before the last message, etc.
                let resolved = (len as i64) + 1 + (*index as i64);
                Some(resolved.clamp(0, len as i64) as usize)
            }
        }
        WorldInfoInjectMode::Target {
            target_role,
            index,
            anchor,
        } => {
            let matching_indices: Vec<usize> = messages
                .iter()
                .enumerate()
                .filter_map(|(i, msg)| (msg.role == *target_role).then_some(i))
                .collect();
            let chosen = resolve_relative_match_index(&matching_indices, *index)?;
            Some(match anchor {
                WorldInfoInjectAnchor::Before => chosen,
                WorldInfoInjectAnchor::After => (chosen + 1).min(len),
            })
        }
        WorldInfoInjectMode::Regex {
            pattern,
            case_insensitive,
            index,
            anchor,
        } => {
            let regex = RegexBuilder::new(pattern)
                .case_insensitive(*case_insensitive)
                .build()
                .ok()?;
            let matching_indices: Vec<usize> = messages
                .iter()
                .enumerate()
                .filter_map(|(i, msg)| regex.is_match(msg.text).ok().filter(|m| *m).map(|_| i))
                .collect();
            let chosen = resolve_relative_match_index(&matching_indices, *index)?;
            Some(match anchor {
                WorldInfoInjectAnchor::Before => chosen,
                WorldInfoInjectAnchor::After => (chosen + 1).min(len),
            })
        }
    }
}

/// Matches a WorldInfo entry by `uid`, `entry_key`, `comment`, `keys`, or a regex pattern
/// (used by EJS `getwi(book, query)` / `getWorldInfo`).
pub fn match_world_entry_by_query(
    entry: &WorldEntry,
    query: &str,
    is_regex: bool,
    regex_flags: &str,
) -> bool {
    let needle = query.trim();
    if needle.is_empty() {
        return false;
    }
    if is_regex {
        let case_insensitive = regex_flags.contains('i') || regex_flags.contains('I');
        let Ok(re) = RegexBuilder::new(needle)
            .case_insensitive(case_insensitive)
            .build()
        else {
            return false;
        };
        if re.is_match(&entry.comment).unwrap_or(false)
            || re.is_match(&entry.entry_key).unwrap_or(false)
        {
            return true;
        }
        return entry.keys.iter().any(|k| re.is_match(k).unwrap_or(false));
    }

    let needle_lower = needle.to_ascii_lowercase();
    let needle_uid = needle.parse::<i64>().ok();
    needle_uid.is_some_and(|uid| entry.uid == uid)
        || entry.entry_key == needle
        || entry.comment.eq_ignore_ascii_case(needle)
        || entry
            .keys
            .iter()
            .any(|k| k.to_ascii_lowercase() == needle_lower)
}

fn resolve_relative_match_index(matches: &[usize], index: i32) -> Option<usize> {
    if matches.is_empty() {
        return None;
    }
    let resolved = if index >= 0 {
        index as usize
    } else {
        let candidate = (matches.len() as i64) + (index as i64);
        if candidate < 0 {
            return None;
        }
        candidate as usize
    };
    matches.get(resolved).copied()
}

fn passes_inject_probability(entry: &WorldEntry, deterministic_seed: u64) -> bool {
    if !entry.use_probability || entry.probability >= 100 {
        return true;
    }
    if entry.probability <= 0 {
        return false;
    }
    let mut hasher = Sha256::new();
    hasher.update(deterministic_seed.to_le_bytes());
    hasher.update(b":wi_inject:");
    hasher.update(entry.canonical_ref().as_bytes());
    let digest = hasher.finalize();
    let sample = u64::from_le_bytes([
        digest[0], digest[1], digest[2], digest[3], digest[4], digest[5], digest[6], digest[7],
    ]);
    let roll = (sample % 100) as i32;
    roll < entry.probability
}

fn extract_inject_attr_segment(comment: &str) -> Option<&str> {
    let lower = comment.to_ascii_lowercase();
    let (start_after_tag, _) = if let Some(pos) = lower.find("@@inject") {
        (pos + "@@inject".len(), true)
    } else {
        let pos = lower.find("@inject")?;
        (pos + "@inject".len(), false)
    };
    let rest = comment[start_after_tag..].trim_start();
    if let Some(after_paren) = rest.strip_prefix('(') {
        let close = find_closing_paren(after_paren).unwrap_or(after_paren.len());
        return Some(after_paren[..close].trim());
    }
    if let Some(after_colon) = rest.strip_prefix(':') {
        return Some(after_colon.trim());
    }
    Some(rest)
}

fn find_closing_paren(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    while i < bytes.len() {
        let b = bytes[i];
        if let Some(q) = quote {
            if b == b'\\' {
                i = (i + 2).min(bytes.len());
                continue;
            }
            if b == q {
                quote = None;
            }
        } else {
            match b {
                b'"' | b'\'' => quote = Some(b),
                b')' => return Some(i),
                _ => {}
            }
        }
        i += 1;
    }
    None
}

fn parse_key_value_attrs(input: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut chars = input.chars().peekable();

    let is_sep = |c: char| matches!(c, ' ' | '\t' | ',' | ';');

    while chars.peek().is_some() {
        while chars.peek().is_some_and(|&c| is_sep(c)) {
            chars.next();
        }
        if chars.peek().is_none() {
            break;
        }
        let mut key = String::new();
        while let Some(&c) = chars.peek() {
            if c == '=' || is_sep(c) {
                break;
            }
            key.push(c);
            chars.next();
        }
        let key = key.trim().to_ascii_lowercase();
        while chars.peek().is_some_and(|&c| matches!(c, ' ' | '\t')) {
            chars.next();
        }
        if chars.peek() != Some(&'=') {
            while chars.peek().is_some_and(|&c| !is_sep(c)) {
                chars.next();
            }
            continue;
        }
        chars.next(); // consume '='
        while chars.peek().is_some_and(|&c| matches!(c, ' ' | '\t')) {
            chars.next();
        }
        let Some(&first) = chars.peek() else {
            break;
        };
        let val = if first == '"' || first == '\'' {
            let quote = first;
            chars.next();
            let mut buf = String::new();
            while let Some(c) = chars.next() {
                if c == '\\' {
                    if let Some(next_ch) = chars.next() {
                        if next_ch == quote || next_ch == '\\' {
                            buf.push(next_ch);
                        } else {
                            // Preserve regex/pattern escapes (e.g. `\d`, `\s`, `\w`, Unicode).
                            buf.push('\\');
                            buf.push(next_ch);
                        }
                    } else {
                        buf.push('\\');
                    }
                    continue;
                }
                if c == quote {
                    break;
                }
                buf.push(c);
            }
            buf
        } else if first == '/' {
            // Support `/pattern/flags` regex literal without surrounding quotes.
            let mut buf = String::new();
            buf.push(chars.next().unwrap());
            while let Some(c) = chars.next() {
                buf.push(c);
                if c == '\\' {
                    if let Some(next_ch) = chars.next() {
                        buf.push(next_ch);
                    }
                    continue;
                }
                if c == '/' {
                    while chars.peek().is_some_and(char::is_ascii_alphabetic) {
                        buf.push(chars.next().unwrap());
                    }
                    break;
                }
            }
            buf.trim().to_string()
        } else {
            let mut buf = String::new();
            while let Some(&c) = chars.peek() {
                if is_sep(c) {
                    break;
                }
                buf.push(c);
                chars.next();
            }
            buf.trim().to_string()
        };

        if !key.is_empty() {
            out.push((key, val));
        }
    }

    out
}

fn parse_regex_literal(raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('/')
        && let Some(last_slash) = rest.rfind('/')
    {
        let pattern = &rest[..last_slash];
        let flags = &rest[last_slash + 1..];
        if flags.chars().all(|c| c.is_ascii_alphabetic()) {
            let case_insensitive = flags.contains('i') || flags.contains('I');
            return (pattern.to_string(), case_insensitive);
        }
    }
    (trimmed.to_string(), false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disabled_entry(uid: i64, order: i64, comment: &str, content: &str) -> WorldEntry {
        let mut e = WorldEntry::new_default("Lore", uid, 0);
        e.disabled = true;
        e.display_order = order;
        e.comment = comment.to_string();
        e.content = content.to_string();
        e
    }

    #[test]
    fn parses_all_three_inject_modes_and_generate_shortcuts() {
        let pos = parse_world_info_inject_spec(
            &disabled_entry(1, 10, "@INJECT(pos=-1, role=user)", "tail user"),
            0,
        )
        .expect("pos");
        assert_eq!(pos.mode, WorldInfoInjectMode::Pos { index: -1 });
        assert_eq!(pos.role, WorldInfoInjectRole::User);

        let target = parse_world_info_inject_spec(
            &disabled_entry(
                2,
                20,
                "Rule @INJECT target=assistant, index=-2, at=before, role=system",
                "before prev assistant",
            ),
            0,
        )
        .expect("target");
        assert_eq!(
            target.mode,
            WorldInfoInjectMode::Target {
                target_role: WorldInfoInjectRole::Assistant,
                index: -2,
                anchor: WorldInfoInjectAnchor::Before,
            }
        );

        let regex = parse_world_info_inject_spec(
            &disabled_entry(3, 30, r#"@INJECT regex="/dragon.*lair/i" at=after"#, "fire"),
            0,
        )
        .expect("regex");
        assert_eq!(
            regex.mode,
            WorldInfoInjectMode::Regex {
                pattern: "dragon.*lair".to_string(),
                case_insensitive: true,
                index: -1,
                anchor: WorldInfoInjectAnchor::After,
            }
        );

        let before = parse_world_info_inject_spec(
            &disabled_entry(4, 1, "[GENERATE:BEFORE] Prelude", "pre"),
            0,
        )
        .expect("before");
        assert_eq!(before.mode, WorldInfoInjectMode::Pos { index: 0 });

        let after = parse_world_info_inject_spec(
            &disabled_entry(5, 1, "[GENERATE:AFTER] Suffix", "post"),
            0,
        )
        .expect("after");
        assert_eq!(after.mode, WorldInfoInjectMode::Pos { index: -1 });
    }

    #[test]
    fn enforces_pos_gt_target_gt_regex_priority_and_order_and_probability() {
        let mut never = disabled_entry(10, 1, "@INJECT pos=0", "never");
        never.use_probability = true;
        never.probability = 0;

        let e_regex = disabled_entry(1, 1, r#"@INJECT regex="hello" at=after"#, "r");
        let e_target_2 = disabled_entry(2, 20, "@INJECT target=user at=before", "t2");
        let e_target_1 = disabled_entry(3, 5, "@INJECT target=user at=before", "t1");
        let e_pos_2 = disabled_entry(4, 50, "@INJECT pos=-1", "p2");
        let e_pos_1 = disabled_entry(5, 10, "@INJECT pos=0", "p1");

        let entries = [never, e_regex, e_target_2, e_target_1, e_pos_2, e_pos_1];
        let collected = collect_world_info_injects(&[("Lore", &entries)], 42, &HashSet::new());
        let contents: Vec<&str> = collected.iter().map(|s| s.content.as_str()).collect();
        assert_eq!(contents, vec!["p1", "p2", "t1", "t2", "r"]);
    }

    #[test]
    fn resolves_indices_for_pos_target_and_regex_modes() {
        let msgs = [
            InjectTargetMessage {
                role: WorldInfoInjectRole::System,
                text: "System prompt",
            },
            InjectTargetMessage {
                role: WorldInfoInjectRole::User,
                text: "Enter the Dragon Lair",
            },
            InjectTargetMessage {
                role: WorldInfoInjectRole::Assistant,
                text: "You see embers.",
            },
            InjectTargetMessage {
                role: WorldInfoInjectRole::User,
                text: "Cast shield",
            },
        ];

        assert_eq!(
            resolve_world_info_inject_index(&WorldInfoInjectMode::Pos { index: 0 }, &msgs),
            Some(0)
        );
        assert_eq!(
            resolve_world_info_inject_index(&WorldInfoInjectMode::Pos { index: -1 }, &msgs),
            Some(4)
        );
        assert_eq!(
            resolve_world_info_inject_index(&WorldInfoInjectMode::Pos { index: -2 }, &msgs),
            Some(3)
        );
        assert_eq!(
            resolve_world_info_inject_index(
                &WorldInfoInjectMode::Target {
                    target_role: WorldInfoInjectRole::User,
                    index: -1,
                    anchor: WorldInfoInjectAnchor::Before,
                },
                &msgs
            ),
            Some(3)
        );
        assert_eq!(
            resolve_world_info_inject_index(
                &WorldInfoInjectMode::Target {
                    target_role: WorldInfoInjectRole::User,
                    index: 0,
                    anchor: WorldInfoInjectAnchor::After,
                },
                &msgs
            ),
            Some(2)
        );
        assert_eq!(
            resolve_world_info_inject_index(
                &WorldInfoInjectMode::Regex {
                    pattern: "dragon lair".to_string(),
                    case_insensitive: true,
                    index: -1,
                    anchor: WorldInfoInjectAnchor::After,
                },
                &msgs
            ),
            Some(2)
        );
    }

    #[test]
    fn matches_world_entries_by_uid_entry_key_comment_keys_and_regex() {
        let mut entry = WorldEntry::new_default("Lore", 42, 0);
        entry.entry_key = "entry_42_key".to_string();
        entry.comment = "Dragon Lair".to_string();
        entry.keys = vec!["Silver Key".to_string(), "Obsidian Gate".to_string()];

        // Empty / whitespace-only queries never match.
        assert!(!match_world_entry_by_query(&entry, "", false, ""));
        assert!(!match_world_entry_by_query(&entry, "   ", false, ""));
        assert!(!match_world_entry_by_query(&entry, "   ", true, "i"));

        // UID matches (with trimming) and rejects non-matching UIDs.
        assert!(match_world_entry_by_query(&entry, "42", false, ""));
        assert!(match_world_entry_by_query(&entry, "  42  ", false, ""));
        assert!(!match_world_entry_by_query(&entry, "43", false, ""));

        // Exact `entry_key` match is case-sensitive.
        assert!(match_world_entry_by_query(
            &entry,
            "entry_42_key",
            false,
            ""
        ));
        assert!(!match_world_entry_by_query(
            &entry,
            "ENTRY_42_KEY",
            false,
            ""
        ));

        // Comment and keys match case-insensitively.
        assert!(match_world_entry_by_query(&entry, "dragon lair", false, ""));
        assert!(match_world_entry_by_query(&entry, "DRAGON LAIR", false, ""));
        assert!(match_world_entry_by_query(&entry, "silver key", false, ""));
        assert!(match_world_entry_by_query(
            &entry,
            "OBSIDIAN GATE",
            false,
            ""
        ));
        assert!(!match_world_entry_by_query(&entry, "Golden Key", false, ""));

        // Regex matching across comment, entry_key, and keys with case sensitivity & flags.
        assert!(match_world_entry_by_query(&entry, "^Dragon.*$", true, ""));
        assert!(!match_world_entry_by_query(&entry, "^dragon.*$", true, ""));
        assert!(match_world_entry_by_query(&entry, "^dragon.*$", true, "i"));
        assert!(match_world_entry_by_query(&entry, "^dragon.*$", true, "I"));
        assert!(match_world_entry_by_query(
            &entry,
            "entry_\\d+_key",
            true,
            ""
        ));
        assert!(match_world_entry_by_query(
            &entry,
            "obsidian\\s+gate",
            true,
            "i"
        ));
        assert!(!match_world_entry_by_query(&entry, "phoenix", true, "i"));

        // Invalid regex returns false without panicking.
        assert!(!match_world_entry_by_query(&entry, "[unclosed", true, "i"));
    }
}
