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

/// A single ECMAScript regex match returned by a [`JsRegexFallback`] engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsRegexMatch {
    /// UTF-8 byte range `[start, end)` in the input string.
    pub start: usize,
    pub end: usize,
    /// Capture groups starting at group 0 (full match); `None` for unmatched optional groups.
    pub numbered_groups: Vec<Option<String>>,
    /// Matched named capture groups (`?<name>`).
    pub named_groups: HashMap<String, String>,
}

/// Bounded ECMAScript engine for unsupported patterns and native backtrack-limit failures.
pub trait JsRegexFallback: Send + Sync {
    fn validate(&self, pattern: &str, flags: &str) -> Result<(), DomainError>;

    fn find_matches(
        &self,
        pattern: &str,
        flags: &str,
        input: &str,
    ) -> Result<Vec<JsRegexMatch>, DomainError>;
}

#[derive(Debug, Clone)]
struct ParsedRegexLiteral {
    pattern: String,
    raw_js_pattern: String,
    global: bool,
    case_insensitive: bool,
    multi_line: bool,
    dot_all: bool,
    js_flags: String,
    sticky: bool,
    unicode_sets: bool,
}

fn canonical_js_flags(raw_flags: &str) -> String {
    let mut out = String::with_capacity(raw_flags.len());
    for flag in ['g', 'i', 'm', 's', 'u', 'v', 'y'] {
        if raw_flags.contains(flag) {
            out.push(flag);
        }
    }
    out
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
            let js_flags = canonical_js_flags(flags);
            return ParsedRegexLiteral {
                pattern: unescape_forward_slashes(pattern),
                raw_js_pattern: pattern.to_string(),
                global: flags.contains('g'),
                case_insensitive: flags.contains('i'),
                multi_line: flags.contains('m'),
                dot_all: flags.contains('s'),
                sticky: flags.contains('y'),
                unicode_sets: flags.contains('v'),
                js_flags,
            };
        }
    }
    ParsedRegexLiteral {
        pattern: raw.to_string(),
        raw_js_pattern: raw.to_string(),
        global: true,
        case_insensitive: false,
        multi_line: false,
        dot_all: false,
        js_flags: "g".to_string(),
        sticky: false,
        unicode_sets: false,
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
    JsFallback { pattern: String, flags: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RegexCacheKey {
    pattern: String,
    raw_js_pattern: String,
    case_insensitive: bool,
    multi_line: bool,
    dot_all: bool,
    js_flags: String,
    sticky: bool,
    unicode_sets: bool,
    has_js_fallback: bool,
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

    fn get_or_compile(
        &self,
        key: RegexCacheKey,
        js_fallback: Option<&dyn JsRegexFallback>,
    ) -> Result<Arc<CompiledRegex>, DomainError> {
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
        let compiled = Arc::new(compile_regex_uncached(&key, js_fallback)?);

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

fn compile_regex_uncached(
    key: &RegexCacheKey,
    js_fallback: Option<&dyn JsRegexFallback>,
) -> Result<CompiledRegex, DomainError> {
    if (key.sticky || key.unicode_sets)
        && let Some(engine) = js_fallback
    {
        engine.validate(&key.raw_js_pattern, &key.js_flags)?;
        return Ok(CompiledRegex::JsFallback {
            pattern: key.raw_js_pattern.clone(),
            flags: key.js_flags.clone(),
        });
    }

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

    match FancyRegexBuilder::new(&prefixed)
        .backtrack_limit(MAX_REGEX_BACKTRACKS)
        .build()
    {
        Ok(fancy) => Ok(CompiledRegex::Fancy(fancy)),
        Err(fancy_err) => {
            if let Some(engine) = js_fallback {
                engine
                    .validate(&key.raw_js_pattern, &key.js_flags)
                    .map_err(|js_err| {
                        DomainError::InvalidData(format!(
                            "Invalid regex pattern `{}`: {fancy_err}; JS regex fallback failed: {js_err}",
                            key.raw_js_pattern
                        ))
                    })?;
                return Ok(CompiledRegex::JsFallback {
                    pattern: key.raw_js_pattern.clone(),
                    flags: key.js_flags.clone(),
                });
            }
            Err(DomainError::InvalidData(format!(
                "Invalid regex pattern `{}`: {fancy_err}",
                key.pattern
            )))
        }
    }
}

fn compile_regex(
    parsed: ParsedRegexLiteral,
    js_fallback: Option<&dyn JsRegexFallback>,
) -> Result<(Arc<CompiledRegex>, bool), DomainError> {
    let global = parsed.global;
    let key = RegexCacheKey {
        pattern: parsed.pattern,
        raw_js_pattern: parsed.raw_js_pattern,
        case_insensitive: parsed.case_insensitive,
        multi_line: parsed.multi_line,
        dot_all: parsed.dot_all,
        js_flags: parsed.js_flags,
        sticky: parsed.sticky,
        unicode_sets: parsed.unicode_sets,
        has_js_fallback: js_fallback.is_some(),
    };
    let compiled = compiled_regex_cache().get_or_compile(key, js_fallback)?;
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
    run_regex_script_with_fallback(script, input, macros, None)
}

/// Applies a single regex script to `input` with an optional ECMAScript fallback.
pub fn run_regex_script_with_fallback(
    script: &RegexScript,
    input: &str,
    macros: Option<&MacroEngine>,
    js_fallback: Option<&dyn JsRegexFallback>,
) -> Result<String, DomainError> {
    run_regex_script_cow(script, input, macros, js_fallback).map(Cow::into_owned)
}

fn run_regex_script_cow<'a>(
    script: &RegexScript,
    input: &'a str,
    macros: Option<&MacroEngine>,
    js_fallback: Option<&dyn JsRegexFallback>,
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
    let (compiled, global) = compile_regex(parsed, js_fallback)?;

    let mut resolved_trims = Vec::with_capacity(script.trim_strings.len());
    for trim in &script.trim_strings {
        if trim.is_empty() {
            continue;
        }
        resolved_trims.push(render_macro_readonly(macros, trim)?);
    }

    let apply_js = |engine: &dyn JsRegexFallback, pattern: &str, flags: &str| {
        apply_js_fallback_regex(
            engine,
            pattern,
            flags,
            input,
            &script.replace_string,
            &resolved_trims,
            macros,
        )
    };
    let result = match compiled.as_ref() {
        CompiledRegex::Standard(re) => apply_standard_regex(
            re,
            input,
            &script.replace_string,
            &resolved_trims,
            global,
            macros,
        ),
        CompiledRegex::Fancy(re) => match apply_fancy_regex(
            re,
            input,
            &script.replace_string,
            &resolved_trims,
            global,
            macros,
        ) {
            Ok(output) => Ok(output),
            Err(FancyApplyError::Replacement(err)) => Err(err),
            Err(FancyApplyError::Match(err)) => match (err, js_fallback) {
                (
                    fancy_regex::Error::RuntimeError(
                        fancy_regex::RuntimeError::BacktrackLimitExceeded,
                    ),
                    Some(engine),
                ) => {
                    // A global search may have replaced earlier matches. Discard that
                    // partial output and retry this script (not the pipeline) exactly once.
                    let parsed = parse_regex_literal(&resolved_find);
                    apply_js(engine, &parsed.raw_js_pattern, &parsed.js_flags)
                }
                (err, _) => Err(DomainError::InvalidData(format!(
                    "Regex execution failed: {err}"
                ))),
            },
        },
        CompiledRegex::JsFallback { pattern, flags } => {
            let Some(engine) = js_fallback else {
                return Err(DomainError::InvalidData(format!(
                    "Regex pattern `{pattern}` requires JS regex fallback engine"
                )));
            };
            apply_js(engine, pattern, flags)
        }
    };
    result.map_err(|err| match err {
        DomainError::InvalidData(detail) => {
            let name = if script.script_name.trim().is_empty() {
                &script.id
            } else {
                &script.script_name
            };
            DomainError::InvalidData(format!("Regex script {name:?}: {detail}"))
        }
        other => other,
    })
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

#[derive(Debug, thiserror::Error)]
enum FancyApplyError {
    #[error(transparent)]
    Match(#[from] fancy_regex::Error),
    #[error(transparent)]
    Replacement(#[from] DomainError),
}

fn apply_fancy_regex<'a>(
    re: &FancyRegex,
    input: &'a str,
    template: &str,
    trim_strings: &[String],
    global: bool,
    macros: Option<&MacroEngine>,
) -> Result<Cow<'a, str>, FancyApplyError> {
    let normalized = replace_match_placeholder(template);
    if !normalized.contains('$') {
        let first_match = re.find_from_pos(input, 0)?;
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
                )
                .into());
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
            match_opt = re.find_from_pos(input, search_from)?;
        }
        out.push_str(&input[last_end..]);
        return Ok(Cow::Owned(out));
    }

    let first_caps = re.captures_from_pos(input, 0)?;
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
            )
            .into());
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
        caps_opt = re.captures_from_pos(input, search_from)?;
    }

    out.push_str(&input[last_end..]);
    Ok(Cow::Owned(out))
}

fn apply_js_fallback_regex<'a>(
    engine: &dyn JsRegexFallback,
    pattern: &str,
    flags: &str,
    input: &'a str,
    template: &str,
    trim_strings: &[String],
    macros: Option<&MacroEngine>,
) -> Result<Cow<'a, str>, DomainError> {
    let matches = engine.find_matches(pattern, flags, input)?;
    if matches.is_empty() {
        return Ok(Cow::Borrowed(input));
    }

    let normalized = replace_match_placeholder(template);
    let has_captures = normalized.contains('$');
    let mut out = String::with_capacity(input.len());
    let mut last_end = 0;

    for matched in matches {
        if matched.start < last_end
            || matched.start > matched.end
            || matched.end > input.len()
            || !input.is_char_boundary(matched.start)
            || !input.is_char_boundary(matched.end)
        {
            return Err(DomainError::InvalidData(format!(
                "JS regex fallback returned invalid match span {}..{} for input length {}",
                matched.start,
                matched.end,
                input.len()
            )));
        }

        out.push_str(&input[last_end..matched.start]);
        if has_captures {
            let replaced = expand_replacement_template(
                &normalized,
                &|idx| matched.numbered_groups.get(idx).cloned().flatten(),
                &|name| matched.named_groups.get(name).cloned(),
                trim_strings,
                macros,
            )?;
            out.push_str(&replaced);
        } else if !normalized.is_empty() {
            let replaced = render_macro_readonly(macros, &normalized)?;
            out.push_str(&replaced);
        }
        if out.len() > MAX_REGEX_OUTPUT_BYTES {
            return Err(DomainError::InvalidData(
                "Regex replacement output exceeded 4 MiB safety cap".to_string(),
            ));
        }
        last_end = matched.end;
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
    apply_regex_scripts_with_fallback(scripts, input, options, macros, None)
}

/// Applies ordered regex scripts (Global -> Preset -> Scoped) with an optional ECMAScript fallback.
pub fn apply_regex_scripts_with_fallback(
    scripts: &[RegexScript],
    input: &str,
    options: RegexExecutionOptions,
    macros: Option<&MacroEngine>,
    js_fallback: Option<&dyn JsRegexFallback>,
) -> Result<String, DomainError> {
    let mut current = Cow::Borrowed(input);
    for script in scripts {
        if !is_regex_script_active(script, options) {
            continue;
        }
        if let Cow::Owned(next) =
            run_regex_script_cow(script, current.as_ref(), macros, js_fallback)?
        {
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

    #[test]
    fn js_fallback_delegates_unsupported_patterns_and_enforces_span_and_size_guards() {
        struct StubJsFallback {
            matches: Vec<JsRegexMatch>,
        }
        impl JsRegexFallback for StubJsFallback {
            fn validate(&self, _pattern: &str, _flags: &str) -> Result<(), DomainError> {
                Ok(())
            }
            fn find_matches(
                &self,
                _pattern: &str,
                _flags: &str,
                _input: &str,
            ) -> Result<Vec<JsRegexMatch>, DomainError> {
                Ok(self.matches.clone())
            }
        }

        // Variable-length lookbehind with nested lookahead is rejected by `fancy-regex`.
        let unsupported = r#"/(?<!<skip>(?:(?!</skip>).)*)<tag>(\w+)</tag>/gs"#;
        let script = sample_script(unsupported, "[$1]");

        // Without fallback, compilation still fails fast with InvalidData.
        assert!(matches!(
            run_regex_script(&script, "<tag>ok</tag>", None),
            Err(DomainError::InvalidData(_))
        ));

        // With fallback, match spans and capture expansion reuse domain replacement guards.
        let valid_fallback = StubJsFallback {
            matches: vec![JsRegexMatch {
                start: 0,
                end: "<tag>ok</tag>".len(),
                numbered_groups: vec![Some("<tag>ok</tag>".to_string()), Some("ok".to_string())],
                named_groups: HashMap::new(),
            }],
        };
        let rendered =
            run_regex_script_with_fallback(&script, "<tag>ok</tag>!", None, Some(&valid_fallback))
                .expect("fallback render");
        assert_eq!(rendered, "[ok]!");

        // Out-of-bounds / non-char-boundary spans from fallback are rejected cleanly.
        let bad_span = StubJsFallback {
            matches: vec![JsRegexMatch {
                start: 1, // inside 3-byte UTF-8 char '你'
                end: 2,
                numbered_groups: vec![Some("x".to_string())],
                named_groups: HashMap::new(),
            }],
        };
        assert!(matches!(
            run_regex_script_with_fallback(&script, "你好", None, Some(&bad_span)),
            Err(DomainError::InvalidData(_))
        ));

        // Replacement exceeding 4 MiB safety cap is rejected on the JS fallback path too.
        let huge = "x".repeat(MAX_REGEX_OUTPUT_BYTES + 1);
        let huge_script = sample_script(unsupported, &huge);
        assert!(matches!(
            run_regex_script_with_fallback(&huge_script, "<tag>ok</tag>", None, Some(&valid_fallback)),
            Err(DomainError::InvalidData(ref msg)) if msg.contains("4 MiB")
        ));
    }

    #[test]
    fn js_fallback_cache_key_isolates_callers_and_preserves_unicode_sets_escaped_slash() {
        use std::sync::Mutex;

        struct RecordingFallback {
            seen_patterns: Mutex<Vec<(String, String)>>,
        }
        impl JsRegexFallback for RecordingFallback {
            fn validate(&self, pattern: &str, flags: &str) -> Result<(), DomainError> {
                self.seen_patterns
                    .lock()
                    .unwrap()
                    .push((pattern.to_string(), flags.to_string()));
                Ok(())
            }
            fn find_matches(
                &self,
                _pattern: &str,
                _flags: &str,
                _input: &str,
            ) -> Result<Vec<JsRegexMatch>, DomainError> {
                Ok(Vec::new())
            }
        }

        // First compile `/sticky_iso/y` without fallback (caches Standard), then with fallback
        // (must not reuse Standard entry), and vice versa with `/sticky_rev/y`.
        let fallback = RecordingFallback {
            seen_patterns: Mutex::new(Vec::new()),
        };
        let sticky_none_first = sample_script("/sticky_iso/y", "X");
        let without =
            run_regex_script(&sticky_none_first, "barsticky_iso", None).expect("without fallback");
        assert_eq!(without, "barX");
        let with = run_regex_script_with_fallback(
            &sticky_none_first,
            "barsticky_iso",
            None,
            Some(&fallback),
        )
        .expect("with fallback");
        assert_eq!(with, "barsticky_iso");

        let sticky_some_first = sample_script("/sticky_rev/y", "X");
        let with_first = run_regex_script_with_fallback(
            &sticky_some_first,
            "barsticky_rev",
            None,
            Some(&fallback),
        )
        .expect("with fallback first");
        assert_eq!(with_first, "barsticky_rev");
        let without_second = run_regex_script(&sticky_some_first, "barsticky_rev", None)
            .expect("without fallback after fallback cache warm");
        assert_eq!(without_second, "barX");

        // `/v` unicodeSets character classes must keep `\/` intact for JS fallback.
        let v_script = sample_script(r#"/[a\/b]/v"#, "Z");
        let _ = run_regex_script_with_fallback(&v_script, "a/b", None, Some(&fallback))
            .expect("/v script");
        let seen = fallback.seen_patterns.lock().unwrap();
        assert!(
            seen.iter()
                .any(|(pat, flags)| pat == r#"[a\/b]"# && flags == "v"),
            "expected preserved escaped slash for /v pattern, got: {seen:?}"
        );
    }
}
