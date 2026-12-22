//! CSS compatibility utilities for legacy WebViews.
//!
//! **Purpose**
//! - Provide a lightweight, dependency-free fallback for CSS Cascade Layers (`@layer`) on older
//!   WebViews (most commonly older Android WebView) that would otherwise ignore rules wrapped in
//!   `@layer` blocks.
//!
//! **Linkage / Data Flow**
//! - Frontend runtime (`src/scripts/extensions/runtime/third-party-runtime.js`) detects missing
//!   `@layer` support and appends `ttCompat=layer` to third-party extension stylesheet URLs.
//! - Host resource service (`src-tauri/crates/tt-application/src/services/host_resource_service/third_party.rs`)
//!   recognizes that query and, for `text/css` responses, uses this module to flatten `@layer`
//!   wrappers before returning bytes.
//!
//! This keeps the browser resource contract intact (`<link rel="stylesheet" href="...">` still
//! loads a real CSS response) while moving expensive preprocessing out of the WebView.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ScanState {
    Normal,
    Comment,
    SingleQuote,
    DoubleQuote,
    UnquotedUrl,
}

fn is_ident_continue(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-' || byte >= 0x80
}

fn ascii_lower(byte: u8) -> u8 {
    if byte.is_ascii_uppercase() {
        byte.to_ascii_lowercase()
    } else {
        byte
    }
}

fn matches_layer_keyword(bytes: &[u8]) -> bool {
    bytes.len() == 5
        && ascii_lower(bytes[0]) == b'l'
        && ascii_lower(bytes[1]) == b'a'
        && ascii_lower(bytes[2]) == b'y'
        && ascii_lower(bytes[3]) == b'e'
        && ascii_lower(bytes[4]) == b'r'
}

fn matches_import_keyword(bytes: &[u8]) -> bool {
    bytes.len() == 6
        && ascii_lower(bytes[0]) == b'i'
        && ascii_lower(bytes[1]) == b'm'
        && ascii_lower(bytes[2]) == b'p'
        && ascii_lower(bytes[3]) == b'o'
        && ascii_lower(bytes[4]) == b'r'
        && ascii_lower(bytes[5]) == b't'
}

fn is_css_whitespace(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | 0x0C)
}

/// Consumes a CSS backslash escape starting at `index` (where `source[index] == b'\\'`).
/// Returns the index immediately after the escape sequence.
fn skip_css_escape(source: &[u8], index: usize) -> usize {
    let next = index + 1;
    if next >= source.len() {
        return next;
    }
    if source[next] == b'\r' && next + 1 < source.len() && source[next + 1] == b'\n' {
        return next + 2;
    }
    next + 1
}

/// Checks if `source[index..]` begins an unquoted `url(` function token (case-insensitive)
/// not preceded by an identifier character. If so, returns the byte index immediately after
/// `url(` and any following whitespace.
fn match_unquoted_url_start(source: &[u8], index: usize) -> Option<usize> {
    if index + 4 > source.len() {
        return None;
    }
    if index > 0 && is_ident_continue(source[index - 1]) {
        return None;
    }
    if ascii_lower(source[index]) != b'u'
        || ascii_lower(source[index + 1]) != b'r'
        || ascii_lower(source[index + 2]) != b'l'
        || source[index + 3] != b'('
    {
        return None;
    }
    let mut cursor = index + 4;
    while cursor < source.len() && is_css_whitespace(source[cursor]) {
        cursor += 1;
    }
    if cursor < source.len() && matches!(source[cursor], b'\'' | b'"') {
        return None;
    }
    Some(cursor)
}

fn find_layer_at_rule_end(source: &[u8], mut index: usize) -> Option<LayerAtRuleEnd> {
    let mut in_comment = false;

    while index < source.len() {
        let byte = source[index];
        if in_comment {
            if byte == b'*' && index + 1 < source.len() && source[index + 1] == b'/' {
                in_comment = false;
                index += 2;
                continue;
            }
            index += 1;
            continue;
        }

        if byte == b'/' && index + 1 < source.len() && source[index + 1] == b'*' {
            in_comment = true;
            index += 2;
            continue;
        }

        if byte == b'\\' {
            index = skip_css_escape(source, index);
            continue;
        }

        match byte {
            b';' => return Some(LayerAtRuleEnd::StatementEnd(index)),
            b'{' => return Some(LayerAtRuleEnd::BlockStart(index)),
            // Valid `@layer` preludes only contain layer identifiers, `.`, `,`, whitespace,
            // comments, and escapes. Stopping immediately on `}`, `(`, `[`, quotes, or `@`
            // prevents crossing enclosing block boundaries and eliminates O(N^2) backtracking
            // on malformed `@layer (` sequences.
            b'}' | b'(' | b')' | b'[' | b']' | b'\'' | b'"' | b'@' => return None,
            _ => {
                index += 1;
            }
        }
    }

    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayerAtRuleEnd {
    StatementEnd(usize),
    BlockStart(usize),
}

fn try_parse_layer_at_rule(source: &[u8], at_index: usize) -> Option<LayerAtRuleEnd> {
    if at_index >= source.len() || source[at_index] != b'@' {
        return None;
    }

    let keyword_start = at_index + 1;
    let keyword_end = keyword_start + 5;
    if keyword_end > source.len() {
        return None;
    }

    if !matches_layer_keyword(&source[keyword_start..keyword_end]) {
        return None;
    }

    if keyword_end < source.len() && is_ident_continue(source[keyword_end]) {
        return None;
    }

    find_layer_at_rule_end(source, keyword_end)
}

fn try_match_import_at_rule(source: &[u8], at_index: usize) -> Option<usize> {
    if at_index >= source.len() || source[at_index] != b'@' {
        return None;
    }

    let keyword_start = at_index + 1;
    let keyword_end = keyword_start + 6;
    if keyword_end > source.len() {
        return None;
    }

    if !matches_import_keyword(&source[keyword_start..keyword_end]) {
        return None;
    }

    if keyword_end < source.len() && is_ident_continue(source[keyword_end]) {
        return None;
    }

    Some(keyword_end)
}

/// Matches a `layer` keyword or `layer(<name>)` clause inside an `@import` prelude at `index`.
/// Returns the byte index immediately after the matched clause.
fn try_match_import_layer_clause(source: &[u8], index: usize) -> Option<usize> {
    if index > 0 && is_ident_continue(source[index - 1]) {
        return None;
    }

    let after_kw = index + 5;
    if after_kw > source.len() || !matches_layer_keyword(&source[index..after_kw]) {
        return None;
    }

    if after_kw < source.len() && source[after_kw] == b'(' {
        let mut cursor = after_kw + 1;
        let mut in_comment = false;

        while cursor < source.len() {
            let byte = source[cursor];
            if in_comment {
                if byte == b'*' && cursor + 1 < source.len() && source[cursor + 1] == b'/' {
                    in_comment = false;
                    cursor += 2;
                    continue;
                }
                cursor += 1;
                continue;
            }
            if byte == b'/' && cursor + 1 < source.len() && source[cursor + 1] == b'*' {
                in_comment = true;
                cursor += 2;
                continue;
            }
            if byte == b'\\' {
                cursor = skip_css_escape(source, cursor);
                continue;
            }
            match byte {
                b')' => return Some(cursor + 1),
                // Valid `@import ... layer(<layer-name>)` only contains identifiers, `.`,
                // whitespace, comments, and escapes. Rejecting nested `(`, quotes, or block
                // delimiters eliminates O(N^2) backtracking on malformed `layer(url(...))`.
                b'(' | b'\'' | b'"' | b';' | b'{' | b'}' | b'[' | b'@' => return None,
                _ => {
                    cursor += 1;
                }
            }
        }

        return None;
    }

    if after_kw < source.len() && is_ident_continue(source[after_kw]) {
        return None;
    }

    Some(after_kw)
}

/// Parses an `@import` at-rule starting at `at_index` and writes it to `output` with any
/// top-level `layer` / `layer(<name>)` clause stripped. Stops cleanly before `}` / `{` or EOF
/// without consuming enclosing block delimiters.
fn rewrite_import_at_rule(
    source: &[u8],
    at_index: usize,
    keyword_end: usize,
    output: &mut Vec<u8>,
) -> usize {
    let mut rewritten = Vec::with_capacity(64);
    rewritten.extend_from_slice(&source[at_index..keyword_end]);

    let mut cursor = keyword_end;
    let mut state = ScanState::Normal;
    let mut escape = false;
    let mut paren_depth: u32 = 0;
    let mut seen_url = false;

    while cursor < source.len() {
        let byte = source[cursor];
        match state {
            ScanState::Comment => {
                if byte == b'*' && cursor + 1 < source.len() && source[cursor + 1] == b'/' {
                    rewritten.push(byte);
                    rewritten.push(b'/');
                    cursor += 2;
                    state = ScanState::Normal;
                    continue;
                }
                rewritten.push(byte);
                cursor += 1;
            }
            ScanState::SingleQuote => {
                rewritten.push(byte);
                if escape {
                    escape = false;
                } else if byte == b'\\' {
                    escape = true;
                } else if byte == b'\'' {
                    state = ScanState::Normal;
                    if paren_depth == 0 {
                        seen_url = true;
                    }
                }
                cursor += 1;
            }
            ScanState::DoubleQuote => {
                rewritten.push(byte);
                if escape {
                    escape = false;
                } else if byte == b'\\' {
                    escape = true;
                } else if byte == b'"' {
                    state = ScanState::Normal;
                    if paren_depth == 0 {
                        seen_url = true;
                    }
                }
                cursor += 1;
            }
            ScanState::UnquotedUrl => {
                rewritten.push(byte);
                if escape {
                    escape = false;
                } else if byte == b'\\' {
                    escape = true;
                } else if byte == b')' {
                    state = ScanState::Normal;
                    if paren_depth == 0 {
                        seen_url = true;
                    }
                }
                cursor += 1;
            }
            ScanState::Normal => {
                if byte == b'\\' {
                    let next = skip_css_escape(source, cursor);
                    rewritten.extend_from_slice(&source[cursor..next]);
                    cursor = next;
                    continue;
                }
                if byte == b'/' && cursor + 1 < source.len() && source[cursor + 1] == b'*' {
                    rewritten.push(byte);
                    rewritten.push(b'*');
                    cursor += 2;
                    state = ScanState::Comment;
                    continue;
                }
                if byte == b'\'' {
                    rewritten.push(byte);
                    cursor += 1;
                    state = ScanState::SingleQuote;
                    escape = false;
                    continue;
                }
                if byte == b'"' {
                    rewritten.push(byte);
                    cursor += 1;
                    state = ScanState::DoubleQuote;
                    escape = false;
                    continue;
                }
                if let Some(url_body_start) = match_unquoted_url_start(source, cursor) {
                    rewritten.extend_from_slice(&source[cursor..url_body_start]);
                    cursor = url_body_start;
                    state = ScanState::UnquotedUrl;
                    escape = false;
                    continue;
                }

                if paren_depth == 0 {
                    if byte == b';' {
                        rewritten.push(byte);
                        cursor += 1;
                        output.extend_from_slice(&rewritten);
                        return cursor;
                    }
                    if byte == b'}' || byte == b'{' {
                        output.extend_from_slice(&source[at_index..cursor]);
                        return cursor;
                    }
                    if seen_url
                        && let Some(mut strip_end) = try_match_import_layer_clause(source, cursor)
                    {
                        let next_byte = source.get(strip_end).copied();
                        if rewritten.last().copied().is_some_and(is_css_whitespace) {
                            if matches!(next_byte, None | Some(b';') | Some(b'}') | Some(b'{')) {
                                while rewritten.len() > keyword_end - at_index
                                    && rewritten.last().copied().is_some_and(is_css_whitespace)
                                {
                                    rewritten.pop();
                                }
                            } else if next_byte.is_some_and(is_css_whitespace) {
                                while strip_end < source.len()
                                    && is_css_whitespace(source[strip_end])
                                {
                                    strip_end += 1;
                                }
                            }
                        } else if next_byte.is_some_and(|b| {
                            !is_css_whitespace(b)
                                && b != b';'
                                && b != b'}'
                                && b != b'{'
                                && b != b'/'
                        }) {
                            rewritten.push(b' ');
                        }
                        cursor = strip_end;
                        continue;
                    }
                }

                match byte {
                    b'(' => {
                        paren_depth = paren_depth.saturating_add(1);
                        rewritten.push(byte);
                    }
                    b')' => {
                        if paren_depth > 0 {
                            paren_depth -= 1;
                            if paren_depth == 0 {
                                seen_url = true;
                            }
                        }
                        rewritten.push(byte);
                    }
                    _ => rewritten.push(byte),
                }
                cursor += 1;
            }
        }
    }

    if state == ScanState::Normal && paren_depth == 0 {
        output.extend_from_slice(&rewritten);
    } else {
        output.extend_from_slice(&source[at_index..cursor]);
    }
    cursor
}

/// Checks whether a stylesheet may contain CSS cascade layer syntax (`@layer` or
/// `@import ... layer(...)` / `@import ... layer`) in ASCII case-insensitive form.
pub fn contains_layer_keyword(source: &[u8]) -> bool {
    let mut has_at_import = false;
    let mut has_layer_word = false;
    let mut index = 0usize;

    while index < source.len() {
        if source[index] == b'@' {
            if index + 6 <= source.len() && matches_layer_keyword(&source[index + 1..index + 6]) {
                return true;
            }
            if index + 7 <= source.len() && matches_import_keyword(&source[index + 1..index + 7]) {
                has_at_import = true;
                if has_layer_word {
                    return true;
                }
            }
        } else if index + 5 <= source.len()
            && matches_layer_keyword(&source[index..index + 5])
            && (index == 0 || !is_ident_continue(source[index - 1]))
            && (index + 5 == source.len() || !is_ident_continue(source[index + 5]))
        {
            has_layer_word = true;
            if has_at_import {
                return true;
            }
        }

        index += 1;
    }

    false
}

/// Flattens CSS cascade layers by removing `@layer ... { ... }` wrappers.
///
/// This is intended for legacy WebViews that don't support cascade layers and would otherwise
/// ignore the full contents of each `@layer` at-rule.
pub fn flatten_css_layers(source: &[u8]) -> Vec<u8> {
    let mut output = Vec::with_capacity(source.len());
    let mut index = 0usize;
    let mut brace_depth: u32 = 0;
    let mut skip_closing_brace_at_depth: Vec<u32> = Vec::new();

    let mut state = ScanState::Normal;
    let mut escape = false;

    while index < source.len() {
        let byte = source[index];
        match state {
            ScanState::Comment => {
                if byte == b'*' && index + 1 < source.len() && source[index + 1] == b'/' {
                    output.push(byte);
                    output.push(b'/');
                    index += 2;
                    state = ScanState::Normal;
                    continue;
                }

                output.push(byte);
                index += 1;
            }
            ScanState::SingleQuote => {
                output.push(byte);

                if escape {
                    escape = false;
                    index += 1;
                    continue;
                }

                if byte == b'\\' {
                    escape = true;
                    index += 1;
                    continue;
                }

                if byte == b'\'' {
                    state = ScanState::Normal;
                }
                index += 1;
            }
            ScanState::DoubleQuote => {
                output.push(byte);

                if escape {
                    escape = false;
                    index += 1;
                    continue;
                }

                if byte == b'\\' {
                    escape = true;
                    index += 1;
                    continue;
                }

                if byte == b'"' {
                    state = ScanState::Normal;
                }
                index += 1;
            }
            ScanState::UnquotedUrl => {
                output.push(byte);

                if escape {
                    escape = false;
                    index += 1;
                    continue;
                }

                if byte == b'\\' {
                    escape = true;
                    index += 1;
                    continue;
                }

                if byte == b')' {
                    state = ScanState::Normal;
                }
                index += 1;
            }
            ScanState::Normal => {
                if byte == b'\\' {
                    let next = skip_css_escape(source, index);
                    output.extend_from_slice(&source[index..next]);
                    index = next;
                    continue;
                }

                if byte == b'/' && index + 1 < source.len() && source[index + 1] == b'*' {
                    output.push(byte);
                    output.push(b'*');
                    index += 2;
                    state = ScanState::Comment;
                    continue;
                }

                if byte == b'\'' {
                    output.push(byte);
                    index += 1;
                    state = ScanState::SingleQuote;
                    escape = false;
                    continue;
                }

                if byte == b'"' {
                    output.push(byte);
                    index += 1;
                    state = ScanState::DoubleQuote;
                    escape = false;
                    continue;
                }

                if let Some(url_body_start) = match_unquoted_url_start(source, index) {
                    output.extend_from_slice(&source[index..url_body_start]);
                    index = url_body_start;
                    state = ScanState::UnquotedUrl;
                    escape = false;
                    continue;
                }

                if byte == b'@' {
                    if let Some(end) = try_parse_layer_at_rule(source, index) {
                        match end {
                            LayerAtRuleEnd::StatementEnd(end_index) => {
                                index = end_index + 1;
                                continue;
                            }
                            LayerAtRuleEnd::BlockStart(block_index) => {
                                brace_depth = brace_depth.saturating_add(1);
                                skip_closing_brace_at_depth.push(brace_depth);
                                index = block_index + 1;
                                continue;
                            }
                        }
                    }

                    if let Some(keyword_end) = try_match_import_at_rule(source, index) {
                        index = rewrite_import_at_rule(source, index, keyword_end, &mut output);
                        continue;
                    }
                }

                match byte {
                    b'{' => {
                        brace_depth = brace_depth.saturating_add(1);
                        output.push(byte);
                    }
                    b'}' => {
                        if skip_closing_brace_at_depth.last() == Some(&brace_depth) {
                            skip_closing_brace_at_depth.pop();
                        } else {
                            output.push(byte);
                        }
                        brace_depth = brace_depth.saturating_sub(1);
                    }
                    _ => output.push(byte),
                }

                index += 1;
            }
        }
    }

    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_layer_statements() {
        let input = br#"@layer base;.x{color:red;}"#;
        let output = flatten_css_layers(input);
        assert_eq!(output, br#".x{color:red;}"#);
    }

    #[test]
    fn flattens_nested_layer_blocks() {
        let input = br#"@layer a{@layer b{.x{color:red;}}}"#;
        let output = flatten_css_layers(input);
        assert_eq!(output, br#".x{color:red;}"#);
    }

    #[test]
    fn ignores_layer_like_sequences_in_strings() {
        let input = br#".x{content:"@layer a{"}@layer a{.y{}}"#;
        let output = flatten_css_layers(input);
        assert_eq!(output, br#".x{content:"@layer a{"}.y{}"#);
    }

    #[test]
    fn ignores_layer_like_sequences_in_comments() {
        let input = br#"/*@layer a{.z{}}*/@layer a{.y{}}"#;
        let output = flatten_css_layers(input);
        assert_eq!(output, br#"/*@layer a{.z{}}*/.y{}"#);
    }

    #[test]
    fn detects_layer_keyword_case_insensitive() {
        assert!(contains_layer_keyword(br#"@LAYER a{.x{}}"#));
        assert!(!contains_layer_keyword(br#".x{color:red;}"#));
    }

    #[test]
    fn malformed_layer_does_not_cross_enclosing_closing_brace() {
        let input = br#".a{@layer broken}.b{color:red;}@layer ok{.c{color:blue;}}"#;
        let output = flatten_css_layers(input);
        assert_eq!(output, br#".a{@layer broken}.b{color:red;}.c{color:blue;}"#);
    }

    #[test]
    fn handles_backslash_escapes_in_normal_state_and_layer_names() {
        let input = br#".a\"b\{c{color:red;}@layer foo\{bar{.d{color:green;}}"#;
        let output = flatten_css_layers(input);
        assert_eq!(output, br#".a\"b\{c{color:red;}.d{color:green;}"#);
    }

    #[test]
    fn handles_unquoted_urls_containing_quotes_comments_braces_and_layer_tokens() {
        let input = br#"@layer a{.bg{background:url(https://example.com/a/*b'c"d{e}@layer/x.png);}@layer b{.ok{color:red;}}}"#;
        let output = flatten_css_layers(input);
        assert_eq!(
            output,
            br#".bg{background:url(https://example.com/a/*b'c"d{e}@layer/x.png);}.ok{color:red;}"#
        );
    }

    #[test]
    fn handles_repeated_malformed_layer_open_parens_in_linear_time() {
        let mut input = Vec::new();
        for _ in 0..20_000 {
            input.extend_from_slice(b"@layer ( ");
        }
        input.extend_from_slice(b"@layer ok{.x{color:red;}}");
        let output = flatten_css_layers(&input);
        assert!(output.ends_with(b".x{color:red;}"));
    }

    #[test]
    fn detects_import_layer_keyword_without_at_layer() {
        assert!(contains_layer_keyword(
            br#"@import "theme.css" layer(base);"#
        ));
        assert!(contains_layer_keyword(
            br#"@IMPORT url("theme.css") LAYER;"#
        ));
        assert!(!contains_layer_keyword(br#"@import "theme.css";"#));
        assert!(!contains_layer_keyword(br#"@import "theme.css" screen;"#));
    }

    #[test]
    fn strips_import_named_and_anonymous_layer_clauses_while_preserving_supports_and_media() {
        assert_eq!(
            flatten_css_layers(br#"@import "theme.css" layer(base);"#),
            br#"@import "theme.css";"#
        );
        assert_eq!(
            flatten_css_layers(br#"@import url("theme.css") layer;"#),
            br#"@import url("theme.css");"#
        );
        assert_eq!(
            flatten_css_layers(
                br#"@IMPORT url(theme.css) LAYER(framework.base) supports(display: flex) screen and (min-width: 400px);"#
            ),
            br#"@IMPORT url(theme.css) supports(display: flex) screen and (min-width: 400px);"#
        );
        assert_eq!(
            flatten_css_layers(br#"@import "theme.css"/*c1*/layer(foo\)bar)/*c2*/screen;"#),
            br#"@import "theme.css"/*c1*//*c2*/screen;"#
        );
    }

    #[test]
    fn preserves_non_layer_imports_containing_layer_in_urls_strings_comments_or_supports() {
        for input in [
            br#"@import "layer.css";"#.as_slice(),
            br#"@import url(layer/theme.css);"#.as_slice(),
            br#"@import url("layer(foo).css");"#.as_slice(),
            br#"@import "theme.css" supports(--layer: 1);"#.as_slice(),
            br#"@import "theme.css" /* layer(base) */ screen;"#.as_slice(),
        ] {
            assert_eq!(
                flatten_css_layers(input),
                input,
                "must not corrupt non-layer import: {}",
                String::from_utf8_lossy(input)
            );
        }
    }

    #[test]
    fn malformed_import_layer_stops_before_closing_brace_without_consuming_it() {
        let input = br#".a{@import "theme.css" layer(base)}.b{color:red;}"#;
        let output = flatten_css_layers(input);
        assert_eq!(output, input);
    }
}
