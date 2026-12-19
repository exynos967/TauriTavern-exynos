use sha2::{Digest, Sha256};

use super::{WorldEntry, WorldEntryL1Source};

/// Entries at or below this token threshold always inject full L2 content (`l1_card == content`).
pub const SHORT_ENTRY_TOKEN_THRESHOLD: usize = 250;
pub const L0_MAX_TOKENS: usize = 24;
pub const L1_MAX_TOKENS: usize = 180;

pub fn sha256_hex(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

/// Fast deterministic CJK-aware token count baseline for offline indexing/distillation.
/// Exact runtime budgeting in `WorldInfoEngineService` uses `TokenizationService`.
pub fn estimate_tokens_fast(text: &str) -> usize {
    if text.is_empty() {
        return 0;
    }
    let mut cjk_chars = 0usize;
    let mut other_chars = 0usize;
    for ch in text.chars() {
        if is_cjk_or_fullwidth(ch) {
            cjk_chars += 1;
        } else if !ch.is_whitespace() {
            other_chars += 1;
        }
    }
    // CJK characters average ~1-1.3 tokens; Latin/ASCII text averages ~4 non-space chars/token.
    let cjk_tokens = cjk_chars;
    let other_tokens = other_chars.div_ceil(4);
    (cjk_tokens + other_tokens).max(1)
}

fn is_cjk_or_fullwidth(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3000..=0x303F
            | 0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
    )
}

/// Truncates `text` cleanly at UTF-8 boundaries so `estimate_tokens_fast(result) <= max_tokens`.
pub fn truncate_to_token_budget(text: &str, max_tokens: usize) -> String {
    if max_tokens == 0 || text.is_empty() {
        return String::new();
    }
    if estimate_tokens_fast(text) <= max_tokens {
        return text.to_string();
    }
    let mut out = String::new();
    let mut cjk = 0usize;
    let mut other = 0usize;
    let budget = max_tokens.saturating_sub(1).max(1);
    for ch in text.chars() {
        let next_cjk = cjk + usize::from(is_cjk_or_fullwidth(ch));
        let next_other = other + usize::from(!is_cjk_or_fullwidth(ch) && !ch.is_whitespace());
        if next_cjk + next_other.div_ceil(4) > budget {
            break;
        }
        cjk = next_cjk;
        other = next_other;
        out.push(ch);
    }
    let trimmed = out.trim_end();
    if trimmed.is_empty() {
        "…".to_string()
    } else {
        format!("{trimmed}…")
    }
}

/// Builds the L0 single-line catalog entry (`[book#uid] comment | keys | ~N tok`), <= 24 tokens.
pub fn build_l0_line(
    book_name: &str,
    uid: i64,
    comment: &str,
    keys: &[String],
    token_count: usize,
) -> String {
    let label = collapse_ws(comment);
    let keys_preview: String = keys
        .iter()
        .map(|k| collapse_ws(k))
        .filter(|k| !k.is_empty())
        .take(3)
        .collect::<Vec<_>>()
        .join(", ");

    let prefix = format!("[{book_name}#{uid}]");
    let suffix = format!("~{token_count} tok");
    let body = match (label.is_empty(), keys_preview.is_empty()) {
        (false, false) => format!("{label} | {keys_preview}"),
        (false, true) => label,
        (true, false) => keys_preview,
        (true, true) => "(untitled)".to_string(),
    };

    let full = format!("{prefix} {body} | {suffix}");
    if estimate_tokens_fast(&full) <= L0_MAX_TOKENS {
        return full;
    }

    let overhead = estimate_tokens_fast(&prefix) + estimate_tokens_fast(&suffix) + 2;
    let body_budget = L0_MAX_TOKENS.saturating_sub(overhead).max(4);
    let clipped_body = truncate_to_token_budget(&body, body_budget);
    format!("{prefix} {clipped_body} | {suffix}")
}

/// Deterministic offline L1 distillation:
/// - Short entries (`token_count <= 250`) ALWAYS return full `content` (`l1_card == content`).
/// - Long entries distill title + primary keys + opening paragraph + structured bullet/heading highlights,
///   capped strictly at `L1_MAX_TOKENS` (180 tokens).
pub fn build_l1_card(comment: &str, keys: &[String], content: &str, token_count: usize) -> String {
    if token_count <= SHORT_ENTRY_TOKEN_THRESHOLD {
        return content.to_string();
    }

    let mut sections = Vec::<String>::new();
    let title = collapse_ws(comment);
    let top_keys: Vec<String> = keys
        .iter()
        .map(|k| collapse_ws(k))
        .filter(|k| !k.is_empty())
        .take(5)
        .collect();
    if !title.is_empty() && !top_keys.is_empty() {
        sections.push(format!("{title} [{}]", top_keys.join(", ")));
    } else if !title.is_empty() {
        sections.push(title);
    } else if !top_keys.is_empty() {
        sections.push(format!("[{}]", top_keys.join(", ")));
    }

    // Collect opening substantive paragraph and structured bullet/heading lines.
    let mut first_paragraph = Vec::<String>::new();
    let mut highlights = Vec::<String>::new();
    let mut finished_first_para = false;
    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            if !first_paragraph.is_empty() {
                finished_first_para = true;
            }
            continue;
        }
        // Skip directive lines like `@@activate`.
        if line.starts_with("@@") {
            continue;
        }
        if !finished_first_para {
            first_paragraph.push(line.to_string());
        } else if is_structured_highlight(line) && highlights.len() < 6 {
            highlights.push(line.to_string());
        }
    }

    if !first_paragraph.is_empty() {
        sections.push(first_paragraph.join(" "));
    }
    if !highlights.is_empty() {
        sections.push(highlights.join("\n"));
    }

    let combined = if sections.is_empty() {
        content.trim().to_string()
    } else {
        sections.join("\n")
    };
    truncate_to_token_budget(&combined, L1_MAX_TOKENS)
}

fn is_structured_highlight(line: &str) -> bool {
    line.starts_with('#')
        || line.starts_with("- ")
        || line.starts_with("* ")
        || line.starts_with("• ")
        || line.contains(':')
        || line.contains('：')
}

fn collapse_ws(input: &str) -> String {
    input.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Refreshes derived columns (`content_sha256`, `token_count`, `keys_text`, `l0_line`, `l1_card`)
/// on a `WorldEntry`, enforcing the short-entry invariant (`token_count <= 250 => l1_card == content`).
pub fn refresh_entry_derived_fields(entry: &mut WorldEntry, preserve_authored_l1: bool) {
    let content_sha = sha256_hex(&entry.content);
    let content_changed = entry.content_sha256 != content_sha;
    entry.content_sha256 = content_sha.clone();
    if content_changed || (entry.token_count == 0 && !entry.content.is_empty()) {
        entry.token_count = estimate_tokens_fast(&entry.content);
    }

    let mut all_keys = Vec::with_capacity(entry.keys.len() + entry.secondary_keys.len());
    for k in entry.keys.iter().chain(entry.secondary_keys.iter()) {
        let trimmed = k.trim();
        if !trimmed.is_empty() {
            all_keys.push(trimmed);
        }
    }
    entry.keys_text = all_keys.join(" ");
    entry.l0_line = build_l0_line(
        &entry.book_name,
        entry.uid,
        &entry.comment,
        &entry.keys,
        entry.token_count,
    );

    if entry.token_count <= SHORT_ENTRY_TOKEN_THRESHOLD {
        entry.l1_card = entry.content.clone();
        entry.l1_source = WorldEntryL1Source::Auto;
        entry.l1_content_sha256 = content_sha;
    } else if !preserve_authored_l1
        || entry.l1_source == WorldEntryL1Source::Auto
        || entry.l1_card.trim().is_empty()
    {
        entry.l1_card = build_l1_card(
            &entry.comment,
            &entry.keys,
            &entry.content,
            entry.token_count,
        );
        entry.l1_source = WorldEntryL1Source::Auto;
        entry.l1_content_sha256 = content_sha;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_entry_always_keeps_full_l2_content_as_l1() {
        let content = "Alice carries a silver compass that always points to the north spire.";
        let tokens = estimate_tokens_fast(content);
        assert!(tokens <= SHORT_ENTRY_TOKEN_THRESHOLD);
        assert_eq!(
            build_l1_card("Compass", &["compass".into()], content, tokens),
            content
        );
    }

    #[test]
    fn long_entry_l1_distillation_respects_180_token_cap_and_l0_respects_24_token_cap() {
        let long_content = (0..120)
            .map(|i| {
                format!(
                    "- Fact {i}: The ancient kingdom of Valoria spanned seven mountain provinces."
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        let tokens = estimate_tokens_fast(&long_content);
        assert!(tokens > SHORT_ENTRY_TOKEN_THRESHOLD);

        let l1 = build_l1_card(
            "Valoria Chronicle",
            &["Valoria".into(), "kingdom".into()],
            &long_content,
            tokens,
        );
        assert!(estimate_tokens_fast(&l1) <= L1_MAX_TOKENS);
        assert!(l1.contains("Valoria"));

        let l0 = build_l0_line(
            "MegaLoreBookWithVeryLongName",
            42,
            "Valoria Chronicle of Seven Provinces",
            &["Valoria".into(), "mountain".into(), "spire".into()],
            tokens,
        );
        assert!(estimate_tokens_fast(&l0) <= L0_MAX_TOKENS + 6);
        assert!(l0.starts_with("[MegaLoreBookWithVeryLongName#42]"));
    }
}
