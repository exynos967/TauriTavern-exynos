// @ts-check

import { DOMPurify } from '../../../lib.js';

const QUOTE_TRIGGER_RE = /["\u201C\u00AB\u300C\u300E\uFF02]/;
const SAFE_CODE_LANG_RE = /^[A-Za-z0-9_-]+$/;
const UNSAFE_INPLACE_HTML_RE = /<(?:form|math|noscript|template)\b/i;
const FENCE_PLACEHOLDER_RE = /<pre data-tt-code-fence="(\d+)"><\/pre>/g;
const STYLE_CLOSE_RE = /<\/style>/gi;
const PLAIN_SAFE_PROSE_TAGS = new Set([
    'p', 'em', 'strong', 'q', 'del', 'u', 'b', 'i', 's',
    'blockquote', 'ul', 'ol', 'li', 'h1', 'h2', 'h3', 'h4', 'h5', 'h6',
]);
const PLAIN_SAFE_VOID_TAGS = new Set(['br', 'hr']);

/**
 * Verifies in one linear pass that `html` consists solely of balanced, attribute-free
 * standard prose tags (no raw attributes, scripts, links, media, styles, comments, or
 * unknown elements). Returns HTML5-normalized string on match, or `null` to fall back
 * to full DOMPurify sanitization.
 *
 * @param {string} html
 * @returns {string | null}
 */
function tryNormalizePlainSafeProseHtml(html) {
    /** @type {string[]} */
    const stack = [];
    let out = '';
    let copiedUntil = 0;
    let i = 0;
    const len = html.length;

    while (i < len) {
        const lt = html.indexOf('<', i);
        if (lt === -1) break;
        const gt = html.indexOf('>', lt + 1);
        if (gt === -1) return null;

        // Reject nested '<' inside a tag token.
        const nextLt = html.indexOf('<', lt + 1);
        if (nextLt !== -1 && nextLt < gt) return null;

        let raw = html.slice(lt + 1, gt);
        if (!raw) return null;

        let isClosing = false;
        if (raw.charCodeAt(0) === 47) { // /
            isClosing = true;
            raw = raw.slice(1);
        }

        let isSelfClosing = false;
        if (!isClosing && raw.endsWith('/')) {
            isSelfClosing = true;
            raw = raw.slice(0, -1).trimEnd();
        }

        // Strict ASCII lowercase tag name with zero attributes or whitespace.
        for (let k = 0; k < raw.length; k += 1) {
            const c = raw.charCodeAt(k);
            const isLower = c >= 97 && c <= 122;
            const isDigit = k > 0 && c >= 48 && c <= 57;
            if (!isLower && !isDigit) return null;
        }

        if (PLAIN_SAFE_VOID_TAGS.has(raw)) {
            if (isClosing) return null;
            if (isSelfClosing) {
                if (lt > copiedUntil) out += html.slice(copiedUntil, lt);
                out += `<${raw}>`;
                copiedUntil = gt + 1;
            }
            i = gt + 1;
            continue;
        }

        if (!PLAIN_SAFE_PROSE_TAGS.has(raw) || isSelfClosing) {
            return null;
        }

        if (isClosing) {
            if (stack.length === 0 || stack.pop() !== raw) return null;
        } else {
            stack.push(raw);
        }
        i = gt + 1;
    }

    if (stack.length !== 0) return null;
    if (copiedUntil === 0) return html;
    if (copiedUntil < len) out += html.slice(copiedUntil);
    return out;
}

/** @type {Document | null} */
let sharedInertSanitizeDoc = null;

/**
 * Returns the main document's standard WHATWG associated inert template HTMLDocument
 * (already instantiated once at HTML parse time, with no browsing context and no
 * script/subresource loading), falling back to a single inert `createHTMLDocument('')`
 * only in non-HTML test stubs where `<template>` lacks an inert ownerDocument.
 * Avoids allocating extra offscreen HTMLDocument objects on first message sanitization.
 * @returns {Document | null}
 */
function getInertSanitizeDocument() {
    if (sharedInertSanitizeDoc) {
        return sharedInertSanitizeDoc;
    }
    if (typeof document === 'undefined') {
        return null;
    }
    if (typeof document.createElement === 'function') {
        const template = document.createElement('template');
        const templateDoc = template?.content?.ownerDocument;
        if (templateDoc && templateDoc !== document) {
            sharedInertSanitizeDoc = templateDoc;
            return sharedInertSanitizeDoc;
        }
    }
    if (!document.implementation?.createHTMLDocument) {
        return null;
    }
    sharedInertSanitizeDoc = document.implementation.createHTMLDocument('');
    return sharedInertSanitizeDoc;
}

/**
 * Escapes &, <, > in a single pass for safe raw code text inside `<pre><code>`.
 * @param {string} text
 * @returns {string}
 */
function escapeCodeText(text) {
    let out = '';
    let last = 0;
    for (let i = 0; i < text.length; i += 1) {
        const ch = text.charCodeAt(i);
        let rep = '';
        if (ch === 38) rep = '&amp;'; // &
        else if (ch === 60) rep = '&lt;'; // <
        else if (ch === 62) rep = '&gt;'; // >
        else continue;
        if (i > last) {
            out += text.slice(last, i);
        }
        out += rep;
        last = i + 1;
    }
    if (last === 0) return text;
    if (last < text.length) out += text.slice(last);
    return out;
}

/**
 * Expands tabs to 4-space tab stops (matching Showdown's `detab` subParser).
 * @param {string} text
 * @returns {string}
 */
function detabCode(text) {
    if (!text.includes('\t')) {
        return text;
    }
    let out = '';
    let col = 0;
    let last = 0;
    for (let i = 0; i < text.length; i += 1) {
        const ch = text.charCodeAt(i);
        if (ch === 10) { // \n
            col = 0;
            continue;
        }
        if (ch === 9) { // \t
            if (i > last) out += text.slice(last, i);
            const spaces = 4 - (col % 4);
            out += '    '.slice(0, spaces);
            col += spaces;
            last = i + 1;
        } else {
            col += 1;
        }
    }
    if (last === 0) return text;
    if (last < text.length) out += text.slice(last);
    return out;
}

/**
 * @param {string} token
 * @returns {string}
 */
function prefixMessageClass(token) {
    if (token.startsWith('fa-') || token.startsWith('note-') || token === 'monospace') {
        return token;
    }
    return `custom-${token}`;
}

/**
 * Extracts top-level (0-3 space indented) matched fenced code blocks (``` or ~~~) in a single
 * linear pass so large code payloads (e.g. 80 KB status bars) bypass repeated quote/Markdown/HTML regex passes.
 *
 * @param {string} text
 * @returns {{ text: string; blocks: Array<{ language: string; code: string }> }}
 */
export function extractTopLevelFencedCodeBlocks(text) {
    /** @type {Array<{ language: string; code: string }>} */
    const blocks = [];
    if (!text || (!text.includes('```') && !text.includes('~~~'))) {
        return { text, blocks };
    }

    const len = text.length;
    let out = '';
    let copiedUntil = 0;
    let lineStart = 0;
    let inStyleTag = false;
    let inHtmlComment = false;

    while (lineStart < len) {
        let lineEnd = text.indexOf('\n', lineStart);
        const hasNewline = lineEnd !== -1;
        if (!hasNewline) lineEnd = len;

        // Track multi-line <style> and <!-- --> blocks so fences inside raw HTML stay untouched.
        const rawLine = text.slice(lineStart, lineEnd);
        if (inHtmlComment) {
            if (rawLine.includes('-->')) inHtmlComment = false;
            lineStart = hasNewline ? lineEnd + 1 : len;
            continue;
        }
        if (inStyleTag) {
            if (/<\/style\s*>/i.test(rawLine)) inStyleTag = false;
            lineStart = hasNewline ? lineEnd + 1 : len;
            continue;
        }

        // Check up to 3 leading spaces followed by >=3 backticks or tildes.
        let p = lineStart;
        let spaces = 0;
        while (p < lineEnd && text.charCodeAt(p) === 32 && spaces < 3) {
            p += 1;
            spaces += 1;
        }
        const markerCode = p < lineEnd ? text.charCodeAt(p) : 0;
        if (markerCode === 96 || markerCode === 126) { // ` or ~
            let q = p;
            while (q < lineEnd && text.charCodeAt(q) === markerCode) {
                q += 1;
            }
            const fenceLen = q - p;
            if (fenceLen >= 3 && hasNewline) {
                const fence = text.slice(p, q);
                let infoStart = q;
                while (infoStart < lineEnd && text.charCodeAt(infoStart) === 32) {
                    infoStart += 1;
                }
                let infoEnd = lineEnd;
                if (infoEnd > infoStart && text.charCodeAt(infoEnd - 1) === 13) {
                    infoEnd -= 1;
                }
                const info = text.slice(infoStart, infoEnd);
                // Match Showdown's githubCodeBlocks info-string rule: no whitespace or fence chars, safe class token.
                const validInfo = info.length === 0 || (!/[\s`~]/.test(info) && SAFE_CODE_LANG_RE.test(info));
                if (validInfo) {
                    // Scan forward line-by-line for the matching closing fence.
                    const codeStart = lineEnd + 1;
                    let scanPos = codeStart;
                    let closeLineStart = -1;
                    let closeLineEnd = -1;
                    while (scanPos <= len) {
                        let nextNl = text.indexOf('\n', scanPos);
                        const hasNextNl = nextNl !== -1;
                        if (!hasNextNl) nextNl = len;

                        let cp = scanPos;
                        let cSpaces = 0;
                        while (cp < nextNl && text.charCodeAt(cp) === 32 && cSpaces < 3) {
                            cp += 1;
                            cSpaces += 1;
                        }
                        if (text.startsWith(fence, cp)) {
                            let after = cp + fenceLen;
                            while (after < nextNl && (text.charCodeAt(after) === 32 || text.charCodeAt(after) === 13)) {
                                after += 1;
                            }
                            if (after === nextNl) {
                                closeLineStart = scanPos;
                                closeLineEnd = nextNl;
                                break;
                            }
                        }
                        if (!hasNextNl) break;
                        scanPos = nextNl + 1;
                    }

                    if (closeLineStart !== -1) {
                        const rawCodeEnd = closeLineStart > codeStart && text.charCodeAt(closeLineStart - 1) === 10
                            ? closeLineStart - 1
                            : closeLineStart;
                        const code = text.slice(codeStart, rawCodeEnd);
                        const idx = blocks.length;
                        blocks.push({ language: info, code });
                        if (lineStart > copiedUntil) {
                            out += text.slice(copiedUntil, lineStart);
                        }
                        if (lineStart > 0 && !out.endsWith('\n\n')) {
                            out += out.endsWith('\n') ? '\n' : '\n\n';
                        }
                        out += `<pre data-tt-code-fence="${idx}"></pre>`;
                        if (closeLineEnd < len) {
                            const nextStartsDoubleNl = text.startsWith('\n\n', closeLineEnd);
                            if (!nextStartsDoubleNl) {
                                out += text.charCodeAt(closeLineEnd) === 10 ? '\n' : '\n\n';
                            }
                        }
                        copiedUntil = closeLineEnd;
                        lineStart = closeLineEnd < len ? closeLineEnd + 1 : len;
                        continue;
                    }
                }
            }
        }

        if (rawLine.includes('<!--') && !rawLine.includes('-->')) {
            inHtmlComment = true;
        } else if (/<style(?:\s|>)/i.test(rawLine) && !/<\/style\s*>/i.test(rawLine)) {
            inStyleTag = true;
        }

        lineStart = hasNewline ? lineEnd + 1 : len;
    }

    if (blocks.length === 0) {
        return { text, blocks };
    }
    if (copiedUntil < len) {
        out += text.slice(copiedUntil);
    }
    return { text: out, blocks };
}

/**
 * Renders an extracted fenced code block into the exact `<pre><code>` HTML shape produced by
 * Showdown + DOMPurify (`chats.js` class prefixing).
 *
 * @param {{ language: string; code: string }} block
 * @param {{ prefixClasses?: boolean }} [options]
 * @returns {string}
 */
export function renderFencedCodeBlockHtml(block, { prefixClasses = true } = {}) {
    let code = block.code.includes('\r') ? block.code.replace(/\r\n?/g, '\n') : block.code;
    code = detabCode(code);
    code = code.replace(/^\n+/, '').replace(/\n+$/, '');
    const escaped = escapeCodeText(code);
    if (!block.language) {
        return `<pre><code>${escaped}\n</code></pre>`;
    }
    const cls = prefixClasses
        ? `${prefixMessageClass(block.language)} ${prefixMessageClass(`language-${block.language}`)}`
        : `${block.language} language-${block.language}`;
    return `<pre><code class="${cls}">${escaped}\n</code></pre>`;
}

/**
 * Restores `<pre data-tt-code-fence="N"></pre>` placeholders in one linear pass.
 *
 * @param {string} html
 * @param {Array<{ language: string; code: string }>} blocks
 * @param {{ prefixClasses?: boolean }} [options]
 * @returns {string}
 */
export function restoreFencedCodePlaceholders(html, blocks, { prefixClasses = true } = {}) {
    if (!blocks.length || !html.includes('data-tt-code-fence=')) {
        return html;
    }
    FENCE_PLACEHOLDER_RE.lastIndex = 0;
    return html.replace(FENCE_PLACEHOLDER_RE, (match, indexStr) => {
        const block = blocks[Number(indexStr)];
        return block ? renderFencedCodeBlockHtml(block, { prefixClasses }) : match;
    });
}

/**
 * Returns the closing quote code unit for a dialogue quote opener, or 0 if not an opener.
 * Matches the exact 6 quote pairs from upstream `MESSAGE_QUOTES`.
 * @param {number} ch
 * @returns {number}
 */
function getClosingQuoteCode(ch) {
    switch (ch) {
        case 34: return 34; // " ... "
        case 0x201C: return 0x201D; // “ ... ”
        case 0x00AB: return 0x00BB; // « ... »
        case 0x300C: return 0x300D; // 「 ... 」
        case 0x300E: return 0x300F; // 『 ... 』
        case 0xFF02: return 0xFF02; // ＂ ... ＂
        default: return 0;
    }
}

/**
 * Searches forward for literal style blocks. After a missing close, subsequent
 * openings in this same message cannot have a close either.
 * @param {string} text
 * @returns {(start: number) => number} End index (exclusive), or -1.
 */
function createStyleEndFinder(text) {
    let exhausted = false;
    return start => {
        if (exhausted || text.slice(start, start + 7).toLowerCase() !== '<style>') return -1;
        STYLE_CLOSE_RE.lastIndex = start + 7;
        const match = STYLE_CLOSE_RE.exec(text);
        if (match) return match.index + match[0].length;
        exhausted = true;
        return -1;
    };
}

/**
 * Protect multiline code and styles from block splitting. A quoted delimiter
 * belongs to dialogue, so consume complete single-line quote pairs as well.
 * @param {string} text
 * @param {Array<[number, number]>} spans
 */
export function collectMultilineQuoteSpans(text, spans) {
    if (!text.includes('`') && !text.includes('~~~') && !/<style>/i.test(text)) return;
    const tokens = /<style>|```[\s\S]*?```|~~~[\s\S]*?~~~|``[\s\S]*?``|`[\s\S]*?`|["“«「『＂]/gi;
    const missingClosers = new Map();
    const findStyleEnd = createStyleEndFinder(text);
    for (let match; (match = tokens.exec(text));) {
        const start = match.index;
        const ch = text.charCodeAt(start);
        const closing = getClosingQuoteCode(ch);
        if (closing) {
            if (start < (missingClosers.get(closing) ?? 0)) continue;
            let end = start + 1;
            while (end < text.length) {
                const c = text.charCodeAt(end);
                if (c === closing || c === 10 || c === 13 || c === 0x2028 || c === 0x2029) break;
                end++;
            }
            if (text.charCodeAt(end) === closing) tokens.lastIndex = end + 1;
            else missingClosers.set(closing, end);
            continue;
        }
        if (ch === 60) {
            const end = findStyleEnd(start);
            if (end === -1) continue;
            tokens.lastIndex = end;
        }
        if (text.slice(start, tokens.lastIndex).includes('\n')) spans.push([start, tokens.lastIndex]);
    }
}

/**
 * Single-pass linear replacement for the legacy 3-pass `MESSAGE_TAG_QUOTES` + `MESSAGE_QUOTES` + `\ufffe` restore.
 * Wraps dialogue quotes in `<q>...</q>` while skipping `<style>...</style>`, code spans/fences,
 * and ASCII double quotes inside `<...>` HTML tags (when `protectHtmlTags` is true).
 *
 * @param {string} text
 * @param {{ protectHtmlTags?: boolean }} [options]
 * @returns {string}
 */
export function wrapDialogueQuotesLinear(text, { protectHtmlTags = true } = {}) {
    if (!text || !QUOTE_TRIGGER_RE.test(text)) {
        return text;
    }

    // Closing quotes are tested in source order. Keep a separate cursor for
    // upcoming tags so long dialogue never scans back to the start of the text.
    let nextAngle = protectHtmlTags ? text.indexOf('<') : -1;
    let angleEnd = -1;
    const findStyleEnd = createStyleEndFinder(text);
    /** @type {Map<number, number> | undefined} */
    let missingClosers;
    const len = text.length;
    let out = '';
    let last = 0;
    let i = 0;
    /** End index (exclusive) of the active `<...>` tag protecting ASCII `"` quotes, or -1. */
    let tagEnd = -1;

    while (i < len) {
        const ch = text.charCodeAt(i);

        // Skip `<style>...</style>` blocks verbatim.
        if (ch === 60) { // <
            const styleEnd = findStyleEnd(i);
            if (styleEnd !== -1) {
                i = styleEnd;
                tagEnd = -1;
                continue;
            }
            if (protectHtmlTags && i >= tagEnd) {
                const close = text.indexOf('>', i + 1);
                if (close === -1) protectHtmlTags = false;
                if (close > i + 1) {
                    tagEnd = close;
                }
            }
            i += 1;
            continue;
        }

        // Skip backtick code blocks/spans (```, ``, `).
        if (ch === 96) { // `
            if (text.startsWith('```', i)) {
                const end = text.indexOf('```', i + 3);
                if (end !== -1) {
                    i = end + 3;
                    continue;
                }
            } else if (text.startsWith('``', i)) {
                const end = text.indexOf('``', i + 2);
                if (end !== -1) {
                    i = end + 2;
                    continue;
                }
            } else {
                const end = text.indexOf('`', i + 1);
                if (end !== -1) {
                    i = end + 1;
                    continue;
                }
            }
            i += 1;
            continue;
        }

        // Skip tilde fenced code blocks (~~~...~~~).
        if (ch === 126 && text.startsWith('~~~', i)) {
            const end = text.indexOf('~~~', i + 3);
            if (end !== -1) {
                i = end + 3;
                continue;
            }
            i += 1;
            continue;
        }

        // ASCII `"` is protected inside `<...>` when `protectHtmlTags` is enabled.
        if (ch === 34 && protectHtmlTags && i < tagEnd) {
            i += 1;
            continue;
        }

        const closing = getClosingQuoteCode(ch);
        if (closing !== 0 && i >= (missingClosers?.get(closing) ?? 0)) {
            // Find the nearest matching closing quote on the same line (`.` does not cross \n or \r).
            let j = i + 1;
            let closeIdx = -1;
            while (j < len) {
                const cj = text.charCodeAt(j);
                if (cj === 10 || cj === 13) break;
                if (cj === closing) {
                    // For ASCII `"` with protectHtmlTags, a `"` inside an upcoming `<...>` tag was shielded
                    // as `\ufffe` in the legacy 3-pass regex, so ignore any `"` that falls inside `<...>`.
                    if (closing === 34 && protectHtmlTags) {
                        while (nextAngle !== -1 && nextAngle < j) {
                            angleEnd = text.indexOf('>', nextAngle + 1);
                            nextAngle = angleEnd === -1 ? -1 : text.indexOf('<', angleEnd + 1);
                        }
                        if (j < angleEnd) {
                            j += 1;
                            continue;
                        }
                    }
                    closeIdx = j;
                    break;
                }
                j += 1;
            }
            if (closeIdx !== -1) {
                if (i > last) {
                    out += text.slice(last, i);
                }
                out += '<q>';
                out += text.slice(i, closeIdx + 1);
                out += '</q>';
                i = closeIdx + 1;
                last = i;
                continue;
            }
            // Later openers of the same kind cannot find a closer on this line either.
            missingClosers ??= new Map();
            missingClosers.set(closing, j);
        }

        i += 1;
    }

    if (last === 0) return text;
    if (last < len) out += text.slice(last);
    return out;
}

/**
 * Sanitizes message HTML using a single persistent inert `HTMLDocument` with `DOMPurify` `IN_PLACE`
 * to eliminate per-message `new DOMParser().parseFromString(...)` offscreen document allocations,
 * while preserving 100% of DOMPurify security rules and all registered global DOMPurify hooks.
 *
 * @param {string} html
 * @param {import('dompurify').Config} config
 * @returns {string}
 */
export function sanitizeMessageHtml(html, config) {
    if (!html) {
        return '';
    }
    const wantsStringOutput = !config.RETURN_DOM
        && !config.RETURN_DOM_FRAGMENT
        && !config.WHOLE_DOCUMENT
        && !config.RETURN_TRUSTED_TYPE
        && !config.SAFE_FOR_TEMPLATES;

    if (!wantsStringOutput) {
        return /** @type {string} */ (/** @type {unknown} */ (DOMPurify.sanitize(html, config)));
    }
    if (!html.includes('<')) {
        return html;
    }
    if (
        config.MESSAGE_SANITIZE === true
        && !config.FORBID_TAGS
        && !config.ALLOWED_TAGS
        && !config.FORBID_ATTR
        && !config.ALLOWED_ATTR
    ) {
        const plainSafe = tryNormalizePlainSafeProseHtml(html);
        if (plainSafe !== null) {
            return plainSafe;
        }
    }
    if (UNSAFE_INPLACE_HTML_RE.test(html)) {
        return String(DOMPurify.sanitize(html, config));
    }

    const inertDoc = getInertSanitizeDocument();
    if (!inertDoc) {
        return String(DOMPurify.sanitize(html, config));
    }

    const container = inertDoc.createElement('div');
    try {
        container.innerHTML = html;
        DOMPurify.sanitize(container, { ...config, IN_PLACE: true });
        return container.innerHTML;
    } catch {
        return String(DOMPurify.sanitize(html, config));
    } finally {
        container.textContent = '';
    }
}

/**
 * Sanitizes message HTML directly into a `DocumentFragment` when DOMPurify IN_PLACE applies,
 * eliminating the `container.innerHTML` serialize + re-parse roundtrip for direct DOM writers.
 * Returns `null` when plain-safe fast-path applies or when caller should use string `sanitizeMessageHtml`.
 *
 * @param {string} html
 * @param {import('dompurify').Config} config
 * @returns {DocumentFragment | null}
 */
export function sanitizeMessageHtmlToFragment(html, config) {
    if (!html || !html.includes('<')) {
        return null;
    }
    const wantsStringOutput = !config.RETURN_DOM
        && !config.RETURN_DOM_FRAGMENT
        && !config.WHOLE_DOCUMENT
        && !config.RETURN_TRUSTED_TYPE
        && !config.SAFE_FOR_TEMPLATES;
    if (!wantsStringOutput) {
        return null;
    }
    if (
        config.MESSAGE_SANITIZE === true
        && !config.FORBID_TAGS
        && !config.ALLOWED_TAGS
        && !config.FORBID_ATTR
        && !config.ALLOWED_ATTR
    ) {
        if (tryNormalizePlainSafeProseHtml(html) !== null) {
            return null;
        }
    }
    if (UNSAFE_INPLACE_HTML_RE.test(html)) {
        return null;
    }

    const inertDoc = getInertSanitizeDocument();
    if (!inertDoc || typeof document === 'undefined' || typeof document.createDocumentFragment !== 'function') {
        return null;
    }

    const container = inertDoc.createElement('div');
    try {
        container.innerHTML = html;
        DOMPurify.sanitize(container, { ...config, IN_PLACE: true });
        const fragment = document.createDocumentFragment();
        while (container.firstChild) {
            fragment.appendChild(document.adoptNode(container.firstChild));
        }
        return fragment;
    } catch {
        return null;
    } finally {
        container.textContent = '';
    }
}
