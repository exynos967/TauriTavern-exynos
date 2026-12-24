use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};

use fancy_regex::{Regex as FancyRegex, RegexBuilder as FancyRegexBuilder};
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::errors::DomainError;
use crate::macro_engine::{MAX_EXPANDED_TEXT_BYTES, MacroEngine};

const MAX_REGEX_BACKTRACKS: usize = 250_000;
const MAX_REGEX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_COMPILED_REGEX_CACHE_ENTRIES: usize = 512;

/// SillyTavern regex placement codes (`src/scripts/extensions/regex/engine.js`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[repr(u8)]
pub enum RegexPlacement {
    MdDisplay = 0,
    UserInput = 1,
    AiOutput = 2,
    SlashCommand = 3,
    WorldInfo = 5,
    Reasoning = 6,
}

impl RegexPlacement {
    pub fn code(self) -> u8 {
        self as u8
    }

    pub fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::MdDisplay),
            1 => Some(Self::UserInput),
            2 => Some(Self::AiOutput),
            3 => Some(Self::SlashCommand),
            5 => Some(Self::WorldInfo),
            6 => Some(Self::Reasoning),
            _ => None,
        }
    }
}

/// Macro substitution mode applied to `find_regex`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[repr(u8)]
pub enum SubstituteFindRegex {
    #[default]
    None = 0,
    Raw = 1,
    Escaped = 2,
}

impl SubstituteFindRegex {
    pub fn from_code(code: u8) -> Self {
        match code {
            1 => Self::Raw,
            2 => Self::Escaped,
            _ => Self::None,
        }
    }
}

/// Execution scope ordering mirrors SillyTavern: Global -> Preset -> Scoped (Character).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RegexScriptScope {
    Global,
    Preset,
    Scoped,
}

/// Lossless SillyTavern `RegexScriptData` domain model.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegexScript {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub script_name: String,
    #[serde(default)]
    pub find_regex: String,
    #[serde(default)]
    pub replace_string: String,
    #[serde(default)]
    pub trim_strings: Vec<String>,
    #[serde(default)]
    pub placement: Vec<u8>,
    #[serde(default)]
    pub disabled: bool,
    #[serde(default)]
    pub markdown_only: bool,
    #[serde(default)]
    pub prompt_only: bool,
    #[serde(default)]
    pub run_on_edit: bool,
    #[serde(default)]
    pub substitute_regex: u8,
    #[serde(default)]
    pub min_depth: Option<i32>,
    #[serde(default)]
    pub max_depth: Option<i32>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct RegexExecutionOptions {
    pub placement: Option<RegexPlacement>,
    pub is_markdown: bool,
    pub is_prompt: bool,
    pub is_edit: bool,
    pub depth: Option<i32>,
}

/// Escapes regex metacharacters identically to SillyTavern `sanitizeRegexMacro`.
pub fn sanitize_regex_macro(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 8);
    for ch in input.chars() {
        match ch {
            '\\' | '^' | '$' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
            | '/' => {
                out.push('\\');
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Checks whether a regex script applies to the given execution context.
pub fn is_regex_script_active(script: &RegexScript, options: RegexExecutionOptions) -> bool {
    if script.disabled || script.find_regex.is_empty() {
        return false;
    }

    // Strict 3-way ephemerality matching ST `isRegexScriptActiveForParams`:
    // markdownOnly runs in display mode; promptOnly runs in prompt mode;
    // neither set runs only in permanent mutation mode.
    let ephemeral_matches = (script.markdown_only && options.is_markdown)
        || (script.prompt_only && options.is_prompt)
        || (!script.markdown_only
            && !script.prompt_only
            && !options.is_markdown
            && !options.is_prompt);
    if !ephemeral_matches {
        return false;
    }

    if options.is_edit && !script.run_on_edit {
        return false;
    }

    if let Some(depth) = options.depth {
        if let Some(min_depth) = script.min_depth
            && min_depth >= -1
            && depth < min_depth
        {
            return false;
        }
        if let Some(max_depth) = script.max_depth
            && max_depth >= 0
            && depth > max_depth
        {
            return false;
        }
    }

    if let Some(placement) = options.placement
        && !script.placement.contains(&placement.code())
    {
        return false;
    }

    true
}

#[derive(Debug, Clone)]
struct ParsedRegexLiteral {
    pattern: String,
    global: bool,
    case_insensitive: bool,
    multi_line: bool,
    dot_all: bool,
}

/// Parses either `/pattern/flags` or a raw regex pattern, matching SillyTavern `regexFromString`.
fn parse_regex_literal(raw: &str) -> ParsedRegexLiteral {
    if let Some(rest) = raw.strip_prefix('/')
        && let Some(last_slash) = rest.rfind('/')
    {
        let pattern = &rest[..last_slash];
        let flags = &rest[last_slash + 1..];
        let valid_flags = flags
            .chars()
            .all(|ch| matches!(ch, 'g' | 'i' | 'm' | 's' | 'u' | 'y' | 'd' | 'v'));
        if valid_flags {
            return ParsedRegexLiteral {
                pattern: unescape_forward_slashes(pattern),
                global: flags.contains('g'),
                case_insensitive: flags.contains('i'),
                multi_line: flags.contains('m'),
                dot_all: flags.contains('s'),
            };
        }
    }
    ParsedRegexLiteral {
        pattern: raw.to_string(),
        global: true,
        case_insensitive: false,
        multi_line: false,
        dot_all: false,
    }
}

fn unescape_forward_slashes(pattern: &str) -> String {
    let mut out = String::with_capacity(pattern.len());
    let mut chars = pattern.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            match chars.peek().copied() {
                Some('/') => {
                    chars.next();
                    out.push('/');
                }
                Some('\\') => {
                    chars.next();
                    out.push('\\');
                    out.push('\\');
                }
                _ => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

enum CompiledRegex {
    Standard(Regex),
    Fancy(FancyRegex),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RegexCacheKey {
    pattern: String,
    case_insensitive: bool,
    multi_line: bool,
    dot_all: bool,
}

struct CachedRegexEntry {
    compiled: Arc<CompiledRegex>,
    last_used: AtomicU64,
}

struct CompiledRegexCache {
    entries: RwLock<HashMap<RegexCacheKey, CachedRegexEntry>>,
    clock: AtomicU64,
}

impl CompiledRegexCache {
    fn new() -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            clock: AtomicU64::new(0),
        }
    }

    fn next_tick(&self) -> u64 {
        self.clock.fetch_add(1, Ordering::Relaxed).wrapping_add(1)
    }

    fn get_or_compile(&self, key: RegexCacheKey) -> Result<Arc<CompiledRegex>, DomainError> {
        {
            let guard = self
                .entries
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(entry) = guard.get(&key) {
                entry.last_used.store(self.next_tick(), Ordering::Relaxed);
                return Ok(Arc::clone(&entry.compiled));
            }
        }

        // Compile outside the lock so expensive NFA/DFA construction never blocks concurrent readers.
        let compiled = Arc::new(compile_regex_uncached(&key)?);

        let mut guard = self
            .entries
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard.get(&key) {
            existing
                .last_used
                .store(self.next_tick(), Ordering::Relaxed);
            return Ok(Arc::clone(&existing.compiled));
        }
        if guard.len() >= MAX_COMPILED_REGEX_CACHE_ENTRIES {
            let evict_count = (MAX_COMPILED_REGEX_CACHE_ENTRIES / 4).max(1);
            let mut by_age: Vec<(u64, RegexCacheKey)> = guard
                .iter()
                .map(|(k, v)| (v.last_used.load(Ordering::Relaxed), k.clone()))
                .collect();
            by_age.select_nth_unstable_by_key(evict_count, |(tick, _)| *tick);
            for (_, stale_key) in by_age.into_iter().take(evict_count) {
                guard.remove(&stale_key);
            }
        }
        let tick = self.next_tick();
        guard.insert(
            key,
            CachedRegexEntry {
                compiled: Arc::clone(&compiled),
                last_used: AtomicU64::new(tick),
            },
        );
        Ok(compiled)
    }
}

fn compiled_regex_cache() -> &'static CompiledRegexCache {
    static CACHE: OnceLock<CompiledRegexCache> = OnceLock::new();
    CACHE.get_or_init(CompiledRegexCache::new)
}

fn compile_regex_uncached(key: &RegexCacheKey) -> Result<CompiledRegex, DomainError> {
    let std_attempt = RegexBuilder::new(&key.pattern)
        .case_insensitive(key.case_insensitive)
        .multi_line(key.multi_line)
        .dot_matches_new_line(key.dot_all)
        .build();
    if let Ok(re) = std_attempt {
        return Ok(CompiledRegex::Standard(re));
    }

    let mut prefixed = String::new();
    if key.case_insensitive || key.multi_line || key.dot_all {
        prefixed.push_str("(?");
        if key.case_insensitive {
            prefixed.push('i');
        }
        if key.multi_line {
            prefixed.push('m');
        }
        if key.dot_all {
            prefixed.push('s');
        }
        prefixed.push(')');
    }
    prefixed.push_str(&key.pattern);

    let fancy = FancyRegexBuilder::new(&prefixed)
        .backtrack_limit(MAX_REGEX_BACKTRACKS)
        .build()
        .map_err(|err| {
            DomainError::InvalidData(format!("Invalid regex pattern `{}`: {err}", key.pattern))
        })?;
    Ok(CompiledRegex::Fancy(fancy))
}

fn compile_regex(parsed: ParsedRegexLiteral) -> Result<(Arc<CompiledRegex>, bool), DomainError> {
    let global = parsed.global;
    let key = RegexCacheKey {
        pattern: parsed.pattern,
        case_insensitive: parsed.case_insensitive,
        multi_line: parsed.multi_line,
        dot_all: parsed.dot_all,
    };
    let compiled = compiled_regex_cache().get_or_compile(key)?;
    Ok((compiled, global))
}

fn render_macro_readonly(macros: Option<&MacroEngine>, text: &str) -> Result<String, DomainError> {
    match macros {
        Some(engine) => Ok(engine.render(text, MAX_EXPANDED_TEXT_BYTES)?.into_owned()),
        None => Ok(text.to_string()),
    }
}

fn filter_trimmed_capture(raw: &str, trim_strings: &[String]) -> String {
    let mut value = raw.to_string();
    for trim in trim_strings {
        if !trim.is_empty() {
            value = value.replace(trim, "");
        }
    }
    value
}

fn expand_replacement_template(
    normalized: &str,
    get_numbered: &dyn Fn(usize) -> Option<String>,
    get_named: &dyn Fn(&str) -> Option<String>,
    trim_strings: &[String],
    macros: Option<&MacroEngine>,
) -> Result<String, DomainError> {
    if normalized.is_empty() {
        return Ok(String::new());
    }
    let mut out = String::with_capacity(normalized.len());
    let bytes = normalized.as_bytes();
    let mut i = 0;

    while i < bytes.len() {
        if bytes[i] == b'$' {
            if i + 1 < bytes.len() && bytes[i + 1] == b'$' {
                out.push('$');
                i += 2;
                continue;
            }
            if i + 1 < bytes.len()
                && bytes[i + 1] == b'<'
                && let Some(close_rel) = normalized[i + 2..].find('>')
            {
                let name = &normalized[i + 2..i + 2 + close_rel];
                if !name.is_empty() {
                    if let Some(val) = get_named(name) {
                        out.push_str(&filter_trimmed_capture(&val, trim_strings));
                    }
                    i += 2 + close_rel + 1;
                    continue;
                }
            }
            let mut j = i + 1;
            while j < bytes.len() && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1
                && let Ok(num) = normalized[i + 1..j].parse::<usize>()
            {
                if let Some(val) = get_numbered(num) {
                    out.push_str(&filter_trimmed_capture(&val, trim_strings));
                }
                i = j;
                continue;
            }
        }
        let ch = normalized[i..].chars().next().expect("valid utf8 boundary");
        out.push(ch);
        i += ch.len_utf8();
    }

    render_macro_readonly(macros, &out)
}

fn replace_match_placeholder(template: &str) -> Cow<'_, str> {
    if !template.contains("{{") {
        return Cow::Borrowed(template);
    }
    let lower = template.to_ascii_lowercase();
    let needle = "{{match}}";
    if !lower.contains(needle) {
        return Cow::Borrowed(template);
    }
    let mut out = String::with_capacity(template.len());
    let mut cursor = 0;
    while let Some(pos) = lower[cursor..].find(needle) {
        let abs = cursor + pos;
        out.push_str(&template[cursor..abs]);
        out.push_str("$0");
        cursor = abs + needle.len();
    }
    out.push_str(&template[cursor..]);
    Cow::Owned(out)
}

/// Applies a single regex script to `input` following SillyTavern semantics.
pub fn run_regex_script(
    script: &RegexScript,
    input: &str,
    macros: Option<&MacroEngine>,
) -> Result<String, DomainError> {
    run_regex_script_cow(script, input, macros).map(Cow::into_owned)
}

fn run_regex_script_cow<'a>(
    script: &RegexScript,
    input: &'a str,
    macros: Option<&MacroEngine>,
) -> Result<Cow<'a, str>, DomainError> {
    if script.disabled || script.find_regex.is_empty() {
        return Ok(Cow::Borrowed(input));
    }

    let resolved_find: Cow<'_, str> = match SubstituteFindRegex::from_code(script.substitute_regex)
    {
        SubstituteFindRegex::None => Cow::Borrowed(&script.find_regex),
        SubstituteFindRegex::Raw => Cow::Owned(render_macro_readonly(macros, &script.find_regex)?),
        SubstituteFindRegex::Escaped => {
            // Substitute macros, escaping regex metacharacters inside substituted pattern.
            let rendered = render_macro_readonly(macros, &script.find_regex)?;
            if let Some(rest) = rendered.strip_prefix('/')
                && let Some(last_slash) = rest.rfind('/')
            {
                let flags = &rest[last_slash + 1..];
                let raw_find_body = script
                    .find_regex
                    .strip_prefix('/')
                    .and_then(|r| r.rfind('/').map(|idx| &r[..idx]))
                    .unwrap_or(&script.find_regex);
                let escaped_body = substitute_escaped_macros(raw_find_body, macros)?;
                Cow::Owned(format!("/{escaped_body}/{flags}"))
            } else {
                Cow::Owned(substitute_escaped_macros(&script.find_regex, macros)?)
            }
        }
    };

    let parsed = parse_regex_literal(&resolved_find);
    let (compiled, global) = compile_regex(parsed)?;

    let mut resolved_trims = Vec::with_capacity(script.trim_strings.len());
    for trim in &script.trim_strings {
        if trim.is_empty() {
            continue;
        }
        resolved_trims.push(render_macro_readonly(macros, trim)?);
    }

    match compiled.as_ref() {
        CompiledRegex::Standard(re) => apply_standard_regex(
            re,
            input,
            &script.replace_string,
            &resolved_trims,
            global,
            macros,
        ),
        CompiledRegex::Fancy(re) => apply_fancy_regex(
            re,
            input,
            &script.replace_string,
            &resolved_trims,
            global,
            macros,
        ),
    }
}

/// Substitutes macros inside a pattern while escaping only the substituted macro values.
fn substitute_escaped_macros(
    pattern: &str,
    macros: Option<&MacroEngine>,
) -> Result<String, DomainError> {
    let Some(engine) = macros else {
        return Ok(pattern.to_string());
    };
    let mut out = String::with_capacity(pattern.len());
    let mut cursor = 0;
    while let Some(rel_start) = pattern[cursor..].find("{{") {
        let start = cursor + rel_start;
        out.push_str(&pattern[cursor..start]);
        if let Some(rel_end) = pattern[start + 2..].find("}}") {
            let end = start + 2 + rel_end + 2;
            let token = &pattern[start..end];
            let rendered = engine.render(token, MAX_EXPANDED_TEXT_BYTES)?;
            out.push_str(&sanitize_regex_macro(&rendered));
            cursor = end;
        } else {
            out.push_str(&pattern[start..]);
            return Ok(out);
        }
    }
    out.push_str(&pattern[cursor..]);
    Ok(out)
}

fn apply_standard_regex<'a>(
    re: &Regex,
    input: &'a str,
    template: &str,
    trim_strings: &[String],
    global: bool,
    macros: Option<&MacroEngine>,
) -> Result<Cow<'a, str>, DomainError> {
    let normalized = replace_match_placeholder(template);
    if !normalized.contains('$') {
        let mut matches = re.find_iter(input);
        let Some(first_match) = matches.next() else {
            return Ok(Cow::Borrowed(input));
        };
        let mut out = String::with_capacity(input.len());
        let mut last_end = 0;
        for m in std::iter::once(first_match).chain(matches) {
            out.push_str(&input[last_end..m.start()]);
            if !normalized.is_empty() {
                let replaced = render_macro_readonly(macros, &normalized)?;
                out.push_str(&replaced);
            }
            if out.len() > MAX_REGEX_OUTPUT_BYTES {
                return Err(DomainError::InvalidData(
                    "Regex replacement output exceeded 4 MiB safety cap".to_string(),
                ));
            }
            last_end = m.end();
            if !global {
                break;
            }
        }
        out.push_str(&input[last_end..]);
        return Ok(Cow::Owned(out));
    }

    let mut matches = re.captures_iter(input);
    let Some(first_caps) = matches.next() else {
        return Ok(Cow::Borrowed(input));
    };

    let mut out = String::with_capacity(input.len());
    let mut last_end = 0;

    for caps in std::iter::once(first_caps).chain(matches) {
        let Some(m) = caps.get(0) else {
            continue;
        };
        out.push_str(&input[last_end..m.start()]);
        let replaced = expand_replacement_template(
            &normalized,
            &|idx| caps.get(idx).map(|g| g.as_str().to_string()),
            &|name| caps.name(name).map(|g| g.as_str().to_string()),
            trim_strings,
            macros,
        )?;
        out.push_str(&replaced);
        if out.len() > MAX_REGEX_OUTPUT_BYTES {
            return Err(DomainError::InvalidData(
                "Regex replacement output exceeded 4 MiB safety cap".to_string(),
            ));
        }
        last_end = m.end();
        if !global {
            break;
        }
    }
    out.push_str(&input[last_end..]);
    Ok(Cow::Owned(out))
}

fn apply_fancy_regex<'a>(
    re: &FancyRegex,
    input: &'a str,
    template: &str,
    trim_strings: &[String],
    global: bool,
    macros: Option<&MacroEngine>,
) -> Result<Cow<'a, str>, DomainError> {
    let normalized = replace_match_placeholder(template);
    if !normalized.contains('$') {
        let first_match = re.find_from_pos(input, 0).map_err(|err| {
            DomainError::InvalidData(format!(
                "Regex execution failed (possible backtracking): {err}"
            ))
        })?;
        let Some(mut match_opt) = first_match.map(Some) else {
            return Ok(Cow::Borrowed(input));
        };

        let mut out = String::with_capacity(input.len());
        let mut last_end = 0;
        while let Some(m) = match_opt.take() {
            out.push_str(&input[last_end..m.start()]);
            if !normalized.is_empty() {
                let replaced = render_macro_readonly(macros, &normalized)?;
                out.push_str(&replaced);
            }
            if out.len() > MAX_REGEX_OUTPUT_BYTES {
                return Err(DomainError::InvalidData(
                    "Regex replacement output exceeded 4 MiB safety cap".to_string(),
                ));
            }
            last_end = m.end();
            if !global {
                break;
            }
            let search_from = if m.start() == m.end() {
                if m.end() >= input.len() {
                    break;
                }
                let next_char_len = input[m.end()..].chars().next().map_or(1, char::len_utf8);
                m.end() + next_char_len
            } else {
                m.end()
            };
            if search_from > input.len() {
                break;
            }
            match_opt = re.find_from_pos(input, search_from).map_err(|err| {
                DomainError::InvalidData(format!(
                    "Regex execution failed (possible backtracking): {err}"
                ))
            })?;
        }
        out.push_str(&input[last_end..]);
        return Ok(Cow::Owned(out));
    }

    let first_caps = re.captures_from_pos(input, 0).map_err(|err| {
        DomainError::InvalidData(format!(
            "Regex execution failed (possible backtracking): {err}"
        ))
    })?;
    let Some(mut caps_opt) = first_caps.map(Some) else {
        return Ok(Cow::Borrowed(input));
    };

    let mut out = String::with_capacity(input.len());
    let mut last_end = 0;

    while let Some(caps) = caps_opt.take() {
        let Some(m) = caps.get(0) else {
            break;
        };
        out.push_str(&input[last_end..m.start()]);
        let replaced = expand_replacement_template(
            &normalized,
            &|idx| caps.get(idx).map(|g| g.as_str().to_string()),
            &|name| caps.name(name).map(|g| g.as_str().to_string()),
            trim_strings,
            macros,
        )?;
        out.push_str(&replaced);
        if out.len() > MAX_REGEX_OUTPUT_BYTES {
            return Err(DomainError::InvalidData(
                "Regex replacement output exceeded 4 MiB safety cap".to_string(),
            ));
        }
        last_end = m.end();
        if !global {
            break;
        }
        let search_from = if m.start() == m.end() {
            if m.end() >= input.len() {
                break;
            }
            let next_char_len = input[m.end()..].chars().next().map_or(1, char::len_utf8);
            m.end() + next_char_len
        } else {
            m.end()
        };
        if search_from > input.len() {
            break;
        }
        caps_opt = re.captures_from_pos(input, search_from).map_err(|err| {
            DomainError::InvalidData(format!(
                "Regex execution failed (possible backtracking): {err}"
            ))
        })?;
    }

    out.push_str(&input[last_end..]);
    Ok(Cow::Owned(out))
}

/// Applies an ordered list of regex scripts (Global -> Preset -> Scoped) to `input`.
pub fn apply_regex_scripts(
    scripts: &[RegexScript],
    input: &str,
    options: RegexExecutionOptions,
    macros: Option<&MacroEngine>,
) -> Result<String, DomainError> {
    let mut current = Cow::Borrowed(input);
    for script in scripts {
        if !is_regex_script_active(script, options) {
            continue;
        }
        if let Cow::Owned(next) = run_regex_script_cow(script, current.as_ref(), macros)? {
            current = Cow::Owned(next);
        }
    }
    Ok(current.into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::macro_engine::MacroCompileInputs;

    fn sample_script(find: &str, replace: &str) -> RegexScript {
        RegexScript {
            id: "s1".to_string(),
            script_name: "Test".to_string(),
            find_regex: find.to_string(),
            replace_string: replace.to_string(),
            trim_strings: Vec::new(),
            placement: vec![RegexPlacement::AiOutput.code()],
            disabled: false,
            markdown_only: false,
            prompt_only: true,
            run_on_edit: false,
            substitute_regex: 0,
            min_depth: None,
            max_depth: None,
            extra: Map::new(),
        }
    }

    #[test]
    fn enforces_ephemerality_depth_and_edit_gates() {
        let mut s = sample_script("/foo/g", "bar");
        s.min_depth = Some(1);
        s.max_depth = Some(3);

        assert!(!is_regex_script_active(
            &s,
            RegexExecutionOptions {
                placement: Some(RegexPlacement::AiOutput),
                is_prompt: false,
                is_markdown: false,
                is_edit: false,
                depth: Some(2),
            }
        ));
        assert!(is_regex_script_active(
            &s,
            RegexExecutionOptions {
                placement: Some(RegexPlacement::AiOutput),
                is_prompt: true,
                is_markdown: false,
                is_edit: false,
                depth: Some(2),
            }
        ));
        assert!(!is_regex_script_active(
            &s,
            RegexExecutionOptions {
                placement: Some(RegexPlacement::AiOutput),
                is_prompt: true,
                is_markdown: false,
                is_edit: false,
                depth: Some(0),
            }
        ));
        assert!(!is_regex_script_active(
            &s,
            RegexExecutionOptions {
                placement: Some(RegexPlacement::AiOutput),
                is_prompt: true,
                is_markdown: false,
                is_edit: true,
                depth: Some(2),
            }
        ));
    }

    #[test]
    fn supports_lookahead_match_placeholder_trim_and_escaped_macro_find() {
        let macros = MacroEngine::from_compile_inputs(MacroCompileInputs {
            char_name: "Alice (v2)".to_string(),
            user_name: "Bob".to_string(),
            ..Default::default()
        });

        // Lookahead (fancy-regex) + {{match}} + trim_strings
        let mut s1 = sample_script("/(?<=\\[)([^\\]]+)(?=\\])/g", "<tag>{{match}}</tag>");
        s1.trim_strings = vec!["!".to_string()];
        let out = apply_regex_scripts(
            &[s1],
            "Status: [HP!100]",
            RegexExecutionOptions {
                placement: Some(RegexPlacement::AiOutput),
                is_prompt: true,
                ..Default::default()
            },
            Some(&macros),
        )
        .expect("apply");
        assert_eq!(out, "Status: [<tag>HP100</tag>]");

        // Escaped macro in find_regex so `(v2)` does not act as a capturing group
        let mut s2 = sample_script("/{{char}}/g", "{{user}}");
        s2.substitute_regex = SubstituteFindRegex::Escaped as u8;
        let out2 = run_regex_script(&s2, "Hello Alice (v2)!", Some(&macros)).expect("escaped");
        assert_eq!(out2, "Hello Bob!");
    }

    #[test]
    fn fancy_regex_catastrophic_backtracking_hits_limit_and_returns_invalid_data() {
        // Lookahead inside the repeated alternation keeps execution in fancy-regex's backtracking
        // VM rather than delegating to the linear-time `regex` engine. On 17 `'a'`s without `'b'`,
        // the backtrack count exceeds `MAX_REGEX_BACKTRACKS` (250_000) while staying under
        // fancy-regex's default 1_000_000 limit.
        let script = sample_script("/^(?:a(?=a)|a)+b/", "x");
        let input = "a".repeat(17);

        let err = run_regex_script(&script, &input, None)
            .expect_err("catastrophic backtracking must fail with InvalidData");
        assert!(
            matches!(err, DomainError::InvalidData(ref msg) if msg.contains("backtrack")),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn replacement_expansion_exceeding_4mib_fails_fast_on_standard_and_fancy_paths() {
        let chunk = "x".repeat(64 * 1024);
        let input = "a".repeat(65); // 65 * 64 KiB = 4,259,840 bytes > MAX_REGEX_OUTPUT_BYTES

        let std_script = sample_script("/a/g", &chunk);
        let std_err = run_regex_script(&std_script, &input, None)
            .expect_err("standard regex expansion above 4 MiB must fail");
        assert!(
            matches!(std_err, DomainError::InvalidData(ref msg) if msg.contains("4 MiB")),
            "unexpected standard regex error: {std_err:?}"
        );

        // Positive lookahead forces the fancy-regex execution path.
        let fancy_script = sample_script("/(?=a)a/g", &chunk);
        let fancy_err = run_regex_script(&fancy_script, &input, None)
            .expect_err("fancy regex expansion above 4 MiB must fail");
        assert!(
            matches!(fancy_err, DomainError::InvalidData(ref msg) if msg.contains("4 MiB")),
            "unexpected fancy regex error: {fancy_err:?}"
        );
    }

    #[test]
    fn global_zero_width_matches_on_multibyte_utf8_advance_by_char_width() {
        // Lookahead zero-width match on CJK text must advance by char::len_utf8(), not 1 byte.
        let cjk_script = sample_script("/(?=.)/g", "|");
        let cjk_out = run_regex_script(&cjk_script, "你好", None).expect("zero-width on CJK");
        assert_eq!(cjk_out, "|你|好");

        // Mixed 1-, 2-, 3-, and 4-byte UTF-8 characters.
        let mixed_out = run_regex_script(&cjk_script, "aé你🦀", None).expect("zero-width mixed");
        assert_eq!(mixed_out, "|a|é|你|🦀");

        // Zero-width match that also matches at end-of-string must terminate cleanly.
        let end_script = sample_script("/(?:(?=.)|$)/g", "|");
        let end_out = run_regex_script(&end_script, "你好", None).expect("zero-width at eof");
        assert_eq!(end_out, "|你|好|");
    }

    #[test]
    fn replacement_handles_escaped_dollar_named_captures_and_non_global_first_match() {
        // `$$` emits a literal `$` without interpolating `$1` or `$<name>`, and `$<name>` expands
        // named captures (including trim_strings) on both standard and fancy regex paths.
        let mut std_named = sample_script(
            "/(?<greeting>\\w+)\\s+(?<target>\\w+)/g",
            "$$1|$$<target>|$<target>:$<greeting>|$<missing>",
        );
        std_named.trim_strings = vec!["_".to_string()];
        let out = run_regex_script(&std_named, "Hi_ World_", None).expect("named replacement");
        assert_eq!(out, "$1|$<target>|World:Hi|");

        let fancy_named = sample_script(
            "/(?<=\\[)(?<key>\\w+)=(?<val>\\w+)(?=\\])/g",
            "$<val>=$$$<key>",
        );
        let fancy_out =
            run_regex_script(&fancy_named, "[hp=100] [mp=50]", None).expect("fancy named");
        assert_eq!(fancy_out, "[100=$hp] [50=$mp]");

        // Without the `g` flag, only the first match is replaced on both standard and fancy paths.
        let std_non_global = sample_script("/foo/i", "bar");
        assert_eq!(
            run_regex_script(&std_non_global, "Foo foo FOO", None).expect("std non-global"),
            "bar foo FOO"
        );

        let fancy_non_global = sample_script("/(?<=@)foo/", "bar");
        assert_eq!(
            run_regex_script(&fancy_non_global, "@foo @foo", None).expect("fancy non-global"),
            "@bar @foo"
        );
    }

    #[test]
    fn compiled_regex_cache_distinguishes_flags_and_handles_eviction() {
        let insensitive = sample_script("/(?<=@)foo/ig", "X");
        let sensitive = sample_script("/(?<=@)foo/g", "X");
        let single_match = sample_script("/(?<=@)foo/i", "X");

        assert_eq!(
            run_regex_script(&insensitive, "@FOO @foo", None).expect("ci global"),
            "@X @X"
        );
        assert_eq!(
            run_regex_script(&sensitive, "@FOO @foo", None).expect("cs global"),
            "@FOO @X"
        );
        assert_eq!(
            run_regex_script(&single_match, "@FOO @foo", None).expect("ci single"),
            "@X @foo"
        );

        // Exceed cache capacity to exercise bounded eviction and verify accuracy afterward.
        for i in 0..(MAX_COMPILED_REGEX_CACHE_ENTRIES + 32) {
            let script = sample_script(&format!("/(?<=#)tok_{i}\\b/g"), "hit");
            let out = run_regex_script(&script, &format!("#tok_{i} tail"), None)
                .expect("cached compile across eviction");
            assert_eq!(out, "#hit tail");
        }
        assert_eq!(
            run_regex_script(&insensitive, "@FOO @foo", None).expect("post-eviction"),
            "@X @X"
        );
    }
}
