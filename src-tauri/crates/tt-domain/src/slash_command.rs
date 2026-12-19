//! High-frequency `triggerSlash` command subset parser & AST (60/95 TavernHelper contract).
//!
//! Any command outside the supported card-script subset fails fast with
//! `DomainError::Unsupported("Unsupported slash command: /<name>")`.

use std::collections::BTreeMap;

use crate::errors::DomainError;

/// Supported high-frequency STscript commands per architecture specification §4.2.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashCommandKind {
    // Message & Generation
    Send,
    SendAs,
    Sys,
    Trigger,
    Gen,
    GenRaw,
    Echo,
    Hide,
    Unhide,
    Del,
    Abort,
    // Variables
    SetVar,
    GetVar,
    AddVar,
    IncVar,
    DecVar,
    FlushVar,
    SetGlobalVar,
    GetGlobalVar,
    // WorldInfo
    GetWi,
    SetWi,
    FindEntry,
    // Pipeline control
    Pass,
    Return,
}

impl SlashCommandKind {
    pub fn from_name(name: &str) -> Option<Self> {
        match name.to_ascii_lowercase().as_str() {
            "send" => Some(Self::Send),
            "sendas" => Some(Self::SendAs),
            "sys" => Some(Self::Sys),
            "trigger" => Some(Self::Trigger),
            "gen" => Some(Self::Gen),
            "genraw" => Some(Self::GenRaw),
            "echo" => Some(Self::Echo),
            "hide" => Some(Self::Hide),
            "unhide" => Some(Self::Unhide),
            "del" => Some(Self::Del),
            "abort" => Some(Self::Abort),
            "setvar" => Some(Self::SetVar),
            "getvar" => Some(Self::GetVar),
            "addvar" => Some(Self::AddVar),
            "incvar" => Some(Self::IncVar),
            "decvar" => Some(Self::DecVar),
            "flushvar" => Some(Self::FlushVar),
            "setglobalvar" => Some(Self::SetGlobalVar),
            "getglobalvar" => Some(Self::GetGlobalVar),
            "getwi" => Some(Self::GetWi),
            "setwi" => Some(Self::SetWi),
            "findentry" => Some(Self::FindEntry),
            "pass" => Some(Self::Pass),
            "return" => Some(Self::Return),
            _ => None,
        }
    }

    /// Recognized named-argument keys per command so arbitrary `label=value` text in
    /// unnamed arguments (e.g. `/echo HP=100` or `/send Gold={{pipe}}`) is preserved verbatim.
    pub fn allowed_named_args(self) -> &'static [&'static str] {
        match self {
            Self::Send | Self::SendAs | Self::Sys => &["name", "at", "compact"],
            Self::Echo => &["severity", "title", "timeout", "await"],
            Self::Gen | Self::GenRaw => &["lock", "instruct", "stop", "length", "as", "system"],
            Self::SetVar
            | Self::GetVar
            | Self::AddVar
            | Self::IncVar
            | Self::DecVar
            | Self::FlushVar
            | Self::SetGlobalVar
            | Self::GetGlobalVar => &["key", "index", "as"],
            Self::GetWi => &["file", "book", "field"],
            Self::SetWi => &["file", "book", "uid", "field"],
            Self::FindEntry => &["file", "book", "field", "exact"],
            Self::Hide
            | Self::Unhide
            | Self::Del
            | Self::Trigger
            | Self::Abort
            | Self::Pass
            | Self::Return => &[],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommandCall {
    pub kind: SlashCommandKind,
    pub raw_name: String,
    pub named_args: BTreeMap<String, String>,
    pub unnamed_arg: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashPipeline {
    pub stages: Vec<SlashCommandCall>,
}

/// Parses a `triggerSlash` command or `|`-separated pipeline into validated AST calls.
/// Rejects unsupported commands and STscript closures fail-fast with `DomainError::Unsupported`.
pub fn parse_slash_pipeline(input: &str) -> Result<SlashPipeline, DomainError> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Ok(SlashPipeline { stages: Vec::new() });
    }

    let raw_stages = split_pipeline_stages(trimmed)?;
    let mut stages = Vec::with_capacity(raw_stages.len());
    for raw in raw_stages {
        let stage = raw.trim();
        if stage.is_empty() {
            continue;
        }
        stages.push(parse_single_stage(stage)?);
    }

    Ok(SlashPipeline { stages })
}

/// Substitutes `{{pipe}}` (case-insensitive) inside argument values with the previous stage result.
pub fn substitute_pipe(text: &str, pipe: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let needle = "{{pipe}}";
    if !lower.contains(needle) {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(pos) = lower[cursor..].find(needle) {
        let abs = cursor + pos;
        out.push_str(&text[cursor..abs]);
        out.push_str(pipe);
        cursor = abs + needle.len();
    }
    out.push_str(&text[cursor..]);
    out
}

fn split_pipeline_stages(input: &str) -> Result<Vec<String>, DomainError> {
    let mut stages = Vec::new();
    let mut current = String::new();
    let mut chars = input.chars().peekable();
    let mut quote: Option<char> = None;

    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(next) = chars.next() {
                if next == '|' {
                    current.push('|');
                } else {
                    current.push('\\');
                    current.push(next);
                }
            } else {
                current.push('\\');
            }
            continue;
        }

        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            current.push(ch);
            continue;
        }

        match ch {
            '"' | '\'' => {
                quote = Some(ch);
                current.push(ch);
            }
            '{' if chars.peek() == Some(&':') => {
                return Err(DomainError::Unsupported(
                    "Unsupported slash syntax: STscript closures ({: ... :}) are not supported"
                        .to_string(),
                ));
            }
            '|' => {
                // `||` is a literal pipe break in STscript; single `|` chains pipeline stages.
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                stages.push(std::mem::take(&mut current));
            }
            _ => current.push(ch),
        }
    }

    if quote.is_some() {
        return Err(DomainError::InvalidData(
            "Unterminated quoted string in slash command".to_string(),
        ));
    }
    stages.push(current);
    Ok(stages)
}

fn parse_single_stage(stage: &str) -> Result<SlashCommandCall, DomainError> {
    if !stage.starts_with('/') {
        // Plain text without leading slash behaves like `/pass <text>` only if empty? No, ST
        // requires `/command`; fail-fast so unexpected script payloads are surfaced clearly.
        return Err(DomainError::InvalidData(format!(
            "Slash command must start with `/`: `{stage}`"
        )));
    }

    let without_slash = &stage[1..];
    let name_end = without_slash
        .find(char::is_whitespace)
        .unwrap_or(without_slash.len());
    let raw_name = &without_slash[..name_end];
    if raw_name.is_empty() {
        return Err(DomainError::InvalidData(
            "Empty slash command name".to_string(),
        ));
    }

    let kind = SlashCommandKind::from_name(raw_name).ok_or_else(|| {
        DomainError::Unsupported(format!("Unsupported slash command: /{raw_name}"))
    })?;

    let rest = without_slash[name_end..].trim_start();
    let (named_args, unnamed_arg) = parse_arguments(kind, rest);

    Ok(SlashCommandCall {
        kind,
        raw_name: raw_name.to_string(),
        named_args,
        unnamed_arg,
    })
}

/// Extracts leading recognized `key=value` / `key="quoted value"` named args and preserves the remainder text.
fn parse_arguments(kind: SlashCommandKind, input: &str) -> (BTreeMap<String, String>, String) {
    let allowed = kind.allowed_named_args();
    let mut named = BTreeMap::new();
    let mut rest = input;

    loop {
        rest = rest.trim_start();
        if rest.is_empty() {
            return (named, String::new());
        }

        // Only consume a leading `identifier=value` token if `identifier` is a recognized named arg.
        let Some((key, val, next_rest)) = try_take_named_arg(rest) else {
            return (named, unquote_if_wrapped(rest));
        };
        let key_lower = key.to_ascii_lowercase();
        if !allowed.contains(&key_lower.as_str()) {
            return (named, unquote_if_wrapped(rest));
        }
        named.insert(key_lower, val);
        rest = next_rest;
    }
}

fn try_take_named_arg(input: &str) -> Option<(String, String, &str)> {
    let eq_idx = input.find('=')?;
    let key = &input[..eq_idx];
    if key.is_empty()
        || !key
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
    {
        return None;
    }

    let after_eq = &input[eq_idx + 1..];
    if let Some(first) = after_eq.chars().next()
        && (first == '"' || first == '\'')
    {
        let mut val = String::new();
        let mut escaped = false;
        let mut byte_pos = first.len_utf8();
        for ch in after_eq[byte_pos..].chars() {
            byte_pos += ch.len_utf8();
            if escaped {
                val.push(ch);
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == first {
                return Some((key.to_string(), val, &after_eq[byte_pos..]));
            }
            val.push(ch);
        }
        return None;
    }

    let end = after_eq.find(char::is_whitespace).unwrap_or(after_eq.len());
    let val = after_eq[..end].to_string();
    Some((key.to_string(), val, &after_eq[end..]))
}

fn unquote_if_wrapped(s: &str) -> String {
    let bytes = s.as_bytes();
    if bytes.len() >= 2
        && ((bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\''))
    {
        let inner = &s[1..s.len() - 1];
        // Only strip outer quotes if no unescaped matching quote appears inside.
        let quote_char = bytes[0] as char;
        let mut escaped = false;
        for ch in inner.chars() {
            if escaped {
                escaped = false;
                continue;
            }
            if ch == '\\' {
                escaped = true;
                continue;
            }
            if ch == quote_char {
                return s.to_string();
            }
        }
        return inner.replace(&format!("\\{quote_char}"), &quote_char.to_string());
    }
    s.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multi_stage_pipeline_with_named_args_and_pipe() {
        let pipeline = parse_slash_pipeline(
            r#"/setvar key=hp 100 | /getvar hp | /echo "Current HP: {{pipe}}""#,
        )
        .expect("parse");
        assert_eq!(pipeline.stages.len(), 3);
        assert_eq!(pipeline.stages[0].kind, SlashCommandKind::SetVar);
        assert_eq!(
            pipeline.stages[0].named_args.get("key").map(String::as_str),
            Some("hp")
        );
        assert_eq!(pipeline.stages[0].unnamed_arg, "100");
        assert_eq!(pipeline.stages[1].kind, SlashCommandKind::GetVar);
        assert_eq!(pipeline.stages[1].unnamed_arg, "hp");
        assert_eq!(pipeline.stages[2].kind, SlashCommandKind::Echo);
        assert_eq!(
            substitute_pipe(&pipeline.stages[2].unnamed_arg, "100"),
            "Current HP: 100"
        );
    }

    #[test]
    fn fails_fast_on_unsupported_commands_and_closures() {
        let err = parse_slash_pipeline("/bg forest.png").expect_err("must reject /bg");
        assert!(matches!(err, DomainError::Unsupported(ref msg) if msg.contains("/bg")));

        let err2 = parse_slash_pipeline("/buttons").expect_err("must reject /buttons");
        assert!(matches!(err2, DomainError::Unsupported(ref msg) if msg.contains("/buttons")));

        let err3 = parse_slash_pipeline("/pass {: /echo hi :}").expect_err("must reject closure");
        assert!(matches!(err3, DomainError::Unsupported(_)));
    }
}
