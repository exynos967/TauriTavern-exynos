use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};

use sha2::{Digest, Sha256};
use tt_contracts::prompt_template::TemplateInjectDirectiveDto;
use tt_domain::errors::DomainError;

pub const DEFAULT_TEMPLATE_CACHE_CAPACITY: usize = 512;

/// Bounded LRU cache of compiled EJS JavaScript function bodies keyed by template SHA-256.
pub struct CompiledTemplateCache {
    capacity: usize,
    inner: Mutex<LruInner>,
}

struct LruInner {
    map: HashMap<[u8; 32], Arc<String>>,
    order: VecDeque<[u8; 32]>,
}

impl CompiledTemplateCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(1),
            inner: Mutex::new(LruInner {
                map: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    pub fn get_or_compile(&self, template: &str) -> Result<Arc<String>, DomainError> {
        let digest: [u8; 32] = Sha256::digest(template.as_bytes()).into();
        {
            let mut guard = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(existing) = guard.map.get(&digest).cloned() {
                if let Some(pos) = guard.order.iter().position(|key| *key == digest) {
                    guard.order.remove(pos);
                }
                guard.order.push_back(digest);
                return Ok(existing);
            }
        }

        let compiled = Arc::new(compile_ejs_template(template)?);
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = guard.map.get(&digest).cloned() {
            return Ok(existing);
        }
        while guard.map.len() >= self.capacity {
            if let Some(evicted) = guard.order.pop_front() {
                guard.map.remove(&evicted);
            } else {
                break;
            }
        }
        guard.map.insert(digest, Arc::clone(&compiled));
        guard.order.push_back(digest);
        Ok(compiled)
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .map
            .len()
    }

    #[cfg(test)]
    pub(crate) fn contains(&self, template: &str) -> bool {
        let digest: [u8; 32] = Sha256::digest(template.as_bytes()).into();
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .map
            .contains_key(&digest)
    }
}

impl Default for CompiledTemplateCache {
    fn default() -> Self {
        Self::new(DEFAULT_TEMPLATE_CACHE_CAPACITY)
    }
}

/// Fast check for EJS tags or inline `@INJECT` directives so plain text bypasses QuickJS.
pub fn contains_template_syntax(text: &str) -> bool {
    text.contains("<%") || text.contains("@INJECT") || text.contains("@@inject")
}

/// Compiles EJS syntax (`<%`, `<%=`, `<%-`, `<%_`, `<%#`, `-%>`, `_%>`, `<%%`, `%%>`) into
/// an executable async JavaScript function body returning the rendered string.
/// Strict-mode safe (no `with`); callers wrap it with `AsyncFunction(...localNames, body)`
/// so both top-level templates and `evalTemplate(tpl, extraData)` share the same cached body.
pub fn compile_ejs_template(template: &str) -> Result<String, DomainError> {
    let mut js = String::with_capacity(template.len() + 256);
    js.push_str(
        "let __tt_out = '';\n\
function print() {\n\
  for (let __tt_i = 0; __tt_i < arguments.length; __tt_i++) {\n\
    __tt_out += __tt_raw(arguments[__tt_i]);\n\
  }\n\
}\n",
    );

    let mut pending_literal = String::new();
    let mut cursor = 0usize;
    let bytes = template.as_bytes();

    while cursor < bytes.len() {
        let Some(rel_open) = template[cursor..].find("<%") else {
            pending_literal.push_str(&template[cursor..].replace("%%>", "%>"));
            break;
        };
        let open = cursor + rel_open;
        pending_literal.push_str(&template[cursor..open].replace("%%>", "%>"));

        // Literal escape `<%%` emits `<%`.
        if template[open..].starts_with("<%%") {
            pending_literal.push_str("<%");
            cursor = open + 3;
            continue;
        }

        let tag_body_start = open + 2;
        let (tag_kind, code_start) = match bytes.get(tag_body_start).copied() {
            Some(b'=') => (TagKind::Escaped, tag_body_start + 1),
            Some(b'-') => (TagKind::Raw, tag_body_start + 1),
            Some(b'#') => (TagKind::Comment, tag_body_start + 1),
            Some(b'_') => {
                trim_trailing_line_whitespace(&mut pending_literal);
                (TagKind::Scriptlet, tag_body_start + 1)
            }
            _ => (TagKind::Scriptlet, tag_body_start),
        };

        let Some(rel_close) = find_ejs_close(&template[code_start..]) else {
            return Err(DomainError::InvalidData(format!(
                "Unclosed EJS tag starting at byte offset {open}"
            )));
        };
        let close = code_start + rel_close;

        let (code_end, trim_mode) = if close > code_start && bytes[close - 1] == b'_' {
            (close - 1, CloseTrim::Whitespace)
        } else if close > code_start && bytes[close - 1] == b'-' {
            (close - 1, CloseTrim::Newline)
        } else {
            (close, CloseTrim::None)
        };

        flush_literal(&mut js, &mut pending_literal);

        let code = template[code_start..code_end].trim();
        match tag_kind {
            TagKind::Comment => {}
            TagKind::Scriptlet => {
                if !code.is_empty() {
                    js.push_str(code);
                    js.push('\n');
                }
            }
            TagKind::Escaped => {
                if !code.is_empty() {
                    js.push_str("__tt_out += __tt_escape(");
                    js.push_str(code);
                    js.push_str(");\n");
                }
            }
            TagKind::Raw => {
                if !code.is_empty() {
                    js.push_str("__tt_out += __tt_raw(");
                    js.push_str(code);
                    js.push_str(");\n");
                }
            }
        }

        cursor = close + 2;
        match trim_mode {
            CloseTrim::None => {}
            CloseTrim::Newline => {
                if template[cursor..].starts_with("\r\n") {
                    cursor += 2;
                } else if template[cursor..].starts_with('\n') {
                    cursor += 1;
                }
            }
            CloseTrim::Whitespace => {
                while cursor < bytes.len() && matches!(bytes[cursor], b' ' | b'\t' | b'\r' | b'\n')
                {
                    cursor += 1;
                }
            }
        }
    }

    flush_literal(&mut js, &mut pending_literal);
    js.push_str("return __tt_out;\n");
    Ok(js)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TagKind {
    Scriptlet,
    Escaped,
    Raw,
    Comment,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CloseTrim {
    None,
    Newline,
    Whitespace,
}

/// Finds the matching `%>` outside JavaScript string literals and line/block comments.
fn find_ejs_close(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let mut quote: Option<u8> = None;
    let mut in_line_comment = false;
    let mut in_block_comment = false;

    while i < bytes.len() {
        let b = bytes[i];
        if in_line_comment {
            if b == b'\n' {
                in_line_comment = false;
            }
            i += 1;
            continue;
        }
        if in_block_comment {
            if b == b'*' && bytes.get(i + 1) == Some(&b'/') {
                in_block_comment = false;
                i += 2;
            } else {
                i += 1;
            }
            continue;
        }
        if let Some(q) = quote {
            if b == b'\\' {
                i = (i + 2).min(bytes.len());
                continue;
            }
            if b == q {
                quote = None;
            }
            i += 1;
            continue;
        }

        match b {
            b'"' | b'\'' | b'`' => {
                quote = Some(b);
                i += 1;
            }
            b'/' if bytes.get(i + 1) == Some(&b'/') => {
                in_line_comment = true;
                i += 2;
            }
            b'/' if bytes.get(i + 1) == Some(&b'*') => {
                in_block_comment = true;
                i += 2;
            }
            b'%' if bytes.get(i + 1) == Some(&b'>') => {
                return Some(i);
            }
            _ => i += 1,
        }
    }
    None
}

fn trim_trailing_line_whitespace(buffer: &mut String) {
    while let Some(ch) = buffer.chars().next_back() {
        if ch == ' ' || ch == '\t' {
            buffer.pop();
        } else {
            break;
        }
    }
}

fn flush_literal(js: &mut String, literal: &mut String) {
    if literal.is_empty() {
        return;
    }
    let encoded = serde_json::to_string(literal).expect("string serialization cannot fail");
    js.push_str("__tt_out += ");
    js.push_str(&encoded);
    js.push_str(";\n");
    literal.clear();
}

/// Extracts inline `@INJECT` / `@@inject` blocks and single-line directives from rendered output,
/// returning `(cleaned_text, directives)`.
///
/// Supported forms:
/// - Block form:
///   ```text
///   @INJECT id=combat priority=100 role=system static=false persistent=false
///   ...body lines...
///   @END_INJECT
///   ```
/// - Inline single-line form:
///   ```text
///   @INJECT(id="note", priority=50, role="system", static=true) Some text
///   ```
pub fn extract_inject_directives(
    text: &str,
    source_label: &str,
) -> (String, Vec<TemplateInjectDirectiveDto>) {
    if !text.contains("@INJECT") && !text.contains("@@inject") {
        return (text.to_string(), Vec::new());
    }

    let mut kept_lines = Vec::new();
    let mut directives = Vec::new();
    let mut auto_idx = 0usize;
    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();
        let header_rest = trimmed
            .strip_prefix("@INJECT")
            .or_else(|| trimmed.strip_prefix("@@inject"));

        if let Some(rest) = header_rest {
            // Inline parenthesized form: `@INJECT(key=val, ...) inline content`
            if let Some(after_paren) = rest.strip_prefix('(')
                && let Some(close_idx) = after_paren.find(')')
            {
                let attrs = &after_paren[..close_idx];
                let inline_body = after_paren[close_idx + 1..].trim();
                auto_idx += 1;
                let mut directive = parse_inject_attrs(attrs, source_label, auto_idx);
                if !inline_body.is_empty() {
                    directive.content = inline_body.to_string();
                    directives.push(directive);
                    i += 1;
                    continue;
                }
                // Parenthesized header followed by multi-line body until `@END_INJECT`
                let (body, next_i) = collect_inject_block(&lines, i + 1);
                directive.content = body;
                directives.push(directive);
                i = next_i;
                continue;
            }

            // Space-separated block form: `@INJECT key=val ...` ... `@END_INJECT`
            if rest.is_empty() || rest.starts_with(char::is_whitespace) {
                auto_idx += 1;
                let mut directive = parse_inject_attrs(rest.trim(), source_label, auto_idx);
                let (body, next_i) = collect_inject_block(&lines, i + 1);
                directive.content = body;
                directives.push(directive);
                i = next_i;
                continue;
            }
        }

        kept_lines.push(line);
        i += 1;
    }

    let mut cleaned = kept_lines.join("\n");
    if text.ends_with('\n') && !cleaned.is_empty() {
        cleaned.push('\n');
    }
    (cleaned, directives)
}

fn collect_inject_block(lines: &[&str], start: usize) -> (String, usize) {
    let mut body = Vec::new();
    let mut idx = start;
    while idx < lines.len() {
        let trimmed = lines[idx].trim();
        if trimmed == "@END_INJECT" || trimmed == "@@end_inject" {
            return (body.join("\n"), idx + 1);
        }
        body.push(lines[idx]);
        idx += 1;
    }
    (body.join("\n"), idx)
}

fn parse_inject_attrs(
    raw: &str,
    source_label: &str,
    auto_idx: usize,
) -> TemplateInjectDirectiveDto {
    let mut id = format!("{source_label}#inject_{auto_idx}");
    let mut priority = 0i32;
    let mut role = "system".to_string();
    let mut static_prefix = false;
    let mut persistent = false;

    for token in raw.split(|c: char| c == ',' || c.is_whitespace()) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let Some((k, v)) = token.split_once('=') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim().trim_matches('"').trim_matches('\'');
        match key.as_str() {
            "id" if !val.is_empty() => id = val.to_string(),
            "priority" | "order" => {
                if let Ok(parsed) = val.parse::<i32>() {
                    priority = parsed;
                }
            }
            "depth" => {
                // Lower depth means closer to the output tail (higher priority in EphemeralTail).
                if let Ok(depth) = val.parse::<i32>() {
                    priority = 10_000 - depth.saturating_mul(10);
                }
            }
            "role" if !val.is_empty() => role = val.to_ascii_lowercase(),
            "static" | "static_prefix" | "staticprefix" => {
                static_prefix = matches!(val.to_ascii_lowercase().as_str(), "true" | "1" | "yes");
            }
            "persistent" | "persist" => {
                persistent = matches!(val.to_ascii_lowercase().as_str(), "true" | "1" | "yes");
            }
            "position" | "zone" => {
                if matches!(
                    val.to_ascii_lowercase().as_str(),
                    "static" | "prefix" | "before"
                ) {
                    static_prefix = true;
                }
            }
            _ => {}
        }
    }

    TemplateInjectDirectiveDto {
        id,
        content: String::new(),
        priority,
        role,
        static_prefix,
        persistent,
        source: Some(source_label.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compiles_all_ejs_tag_variants_and_caches_with_lru_eviction() {
        let cache = CompiledTemplateCache::new(2);
        let tpl_a = "Hi <%= name %> <%# comment %><%_ if (ok) { -%>\n<%- raw %><%_ } _%>";
        let tpl_b = "<%= 1 %>";
        let tpl_c = "<%= 2 %>";

        let a = cache.get_or_compile(tpl_a).expect("compile a");
        assert!(a.contains("__tt_escape(name)"));
        assert!(a.contains("__tt_raw(raw)"));
        assert!(!a.contains("comment"));

        let b = cache.get_or_compile(tpl_b).expect("compile b");
        assert_eq!(cache.len(), 2);

        // Touch oldest entry (`tpl_a`) so `tpl_b` becomes least-recently-used.
        let a_hit = cache.get_or_compile(tpl_a).expect("cache hit a");
        assert!(Arc::ptr_eq(&a, &a_hit));

        // Inserting `tpl_c` must evict `tpl_b` while keeping the touched `tpl_a`.
        let c = cache.get_or_compile(tpl_c).expect("compile c");
        assert_eq!(cache.len(), 2);
        assert!(cache.contains(tpl_a));
        assert!(cache.contains(tpl_c));
        assert!(!cache.contains(tpl_b));

        // `tpl_a` is served directly from cache; `tpl_b` must recompile and evict `tpl_c`.
        let a_still_cached = cache.get_or_compile(tpl_a).expect("a still cached");
        assert!(Arc::ptr_eq(&a, &a_still_cached));

        let b_recompiled = cache.get_or_compile(tpl_b).expect("recompile b");
        assert!(!Arc::ptr_eq(&b, &b_recompiled));
        assert_eq!(cache.len(), 2);
        assert!(cache.contains(tpl_a));
        assert!(cache.contains(tpl_b));
        assert!(!cache.contains(tpl_c));
        assert!(!c.is_empty());
    }

    #[test]
    fn extracts_inline_and_block_inject_directives() {
        let input = "Before\n@INJECT id=status priority=250 role=system persistent=true\nHP: 42\n@END_INJECT\n@INJECT(id=\"hint\", static=true) Static rule\nAfter";
        let (cleaned, directives) = extract_inject_directives(input, "preset:main");
        assert_eq!(cleaned, "Before\nAfter");
        assert_eq!(directives.len(), 2);
        assert_eq!(directives[0].id, "status");
        assert_eq!(directives[0].priority, 250);
        assert!(directives[0].persistent);
        assert!(!directives[0].static_prefix);
        assert_eq!(directives[0].content, "HP: 42");
        assert_eq!(directives[1].id, "hint");
        assert!(directives[1].static_prefix);
        assert_eq!(directives[1].content, "Static rule");
    }

    fn execute_compiled_template(template: &str) -> String {
        use tt_adapter_quickjs::rquickjs::{Function, Promise};
        use tt_adapter_quickjs::{QuickJsSandbox, SandboxInterrupt, SandboxLimits};

        let body = compile_ejs_template(template).expect("template must compile");
        let sandbox = QuickJsSandbox::new(SandboxLimits::default(), SandboxInterrupt::new())
            .expect("sandbox");
        let context = sandbox.new_full_context().expect("context");
        context
            .with(|ctx| -> tt_adapter_quickjs::rquickjs::Result<String> {
                ctx.eval::<(), _>(
                    r#"
                    function __tt_escape(v) {
                        if (v === null || v === undefined) return '';
                        return String(v)
                            .replace(/&/g, '&amp;')
                            .replace(/</g, '&lt;')
                            .replace(/>/g, '&gt;')
                            .replace(/"/g, '&quot;')
                            .replace(/'/g, '&#39;');
                    }
                    function __tt_raw(v) {
                        return v === null || v === undefined ? '' : String(v);
                    }
                    const __AsyncFn = Object.getPrototypeOf(async function () {}).constructor;
                    function __run(body) {
                        return new __AsyncFn(body)();
                    }
                    "#,
                )?;
                let run: Function = ctx.globals().get("__run")?;
                let promise: Promise = run.call((body,))?;
                promise.finish::<String>()
            })
            .expect("compiled template must execute cleanly")
    }

    #[test]
    fn ignores_closing_tag_inside_strings_and_comments() {
        let template = concat!(
            "<% const single = 'a %> b \\' %> c';",
            " const dbl = \"d %> e \\\" %> f\";",
            " const tmpl = `g %> h \\` %> i`;",
            " // %> line comment should not close tag\n",
            " /* %> block comment\n %> still comment */",
            " const tail = 'ok'; %>",
            "<%- single %>|<%- dbl %>|<%- tmpl %>|<%- tail %>"
        );

        let rendered = execute_compiled_template(template);
        assert_eq!(rendered, "a %> b ' %> c|d %> e \" %> f|g %> h ` %> i|ok");
    }

    #[test]
    fn reports_exact_byte_offset_for_unclosed_ejs_tags() {
        let cases = [
            ("<% unclosed", 0usize),
            ("prefix <% unclosed", 7usize),
            // Two 3-byte UTF-8 chars ("你好") + 1 space = 7 bytes before `<%`.
            ("你好 <% unclosed", 7usize),
            ("ok <%= 1 %> tail <% unclosed", 17usize),
            ("<%% escaped then <% unclosed", 17usize),
            // `%>` inside string literals or comments does not close the tag.
            ("<% const s = '%>';", 0usize),
            ("<% // %>", 0usize),
            ("<% /* %>", 0usize),
        ];

        for (template, expected_offset) in cases {
            let err = compile_ejs_template(template).expect_err(template);
            assert!(
                matches!(
                    err,
                    DomainError::InvalidData(ref msg)
                        if msg == &format!("Unclosed EJS tag starting at byte offset {expected_offset}")
                ),
                "template={template:?}, err={err:?}"
            );
        }
    }

    #[test]
    fn handles_delimiter_escapes_and_html_escaping_vs_raw_output() {
        // `<%%` emits `<%` and `%%>` emits `%>` both before tags and in trailing text.
        let escaped_delims =
            execute_compiled_template("A %%> B <%%= literal %%> C <%= 1 + 2 %> D <%% E %%>");
        assert_eq!(escaped_delims, "A %> B <%= literal %> C 3 D <% E %>");

        // `<%= %>` HTML-escapes `& < > " '` while `<%- %>` emits raw text.
        let html = execute_compiled_template(
            r#"<%= '<script>a & "b" \'c\'</script>' %>|<%- '<b>raw</b>' %>|<%= null %>|<%= undefined %>"#,
        );
        assert_eq!(
            html,
            "&lt;script&gt;a &amp; &quot;b&quot; &#39;c&#39;&lt;/script&gt;|<b>raw</b>||"
        );
    }
}
