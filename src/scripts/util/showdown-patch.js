const SPAN_TOKEN_RE = /¨C(\d+)C/g;
const MAX_NESTING_DEPTH = 64;

/**
 * Patches showdown to unrestrictedly unhash HTML spans in O(N) time with memoization.
 * @param {import('showdown')} showdown The showdown object to patch
 */
export function addShowdownPatch(showdown) {
    showdown.subParser('unhashHTMLSpans', function (text, options, globals) {
        'use strict';
        text = globals.converter._dispatch('unhashHTMLSpans.before', text, options, globals);

        const spans = globals.gHtmlSpans;
        if (spans.length > 0 && text.includes('¨C')) {
            /** @type {Array<string | undefined>} */
            const resolved = new Array(spans.length);
            /** @type {Uint8Array} */
            const visiting = new Uint8Array(spans.length);

            const resolveSpan = (index, depth) => {
                if (resolved[index] !== undefined) {
                    return resolved[index];
                }
                const raw = spans[index];
                if (typeof raw !== 'string') {
                    return undefined;
                }
                if (!raw.includes('¨C')) {
                    resolved[index] = raw;
                    return raw;
                }
                if (depth >= MAX_NESTING_DEPTH || visiting[index]) {
                    console.error('maximum nesting of spans reached!!!');
                    return raw;
                }
                visiting[index] = 1;
                const expanded = raw.replace(SPAN_TOKEN_RE, (match, numStr) => {
                    const nestedIndex = Number(numStr);
                    if (nestedIndex < 0 || nestedIndex >= spans.length) {
                        return match;
                    }
                    const nested = resolveSpan(nestedIndex, depth + 1);
                    return nested === undefined ? match : nested;
                });
                visiting[index] = 0;
                resolved[index] = expanded;
                return expanded;
            };

            text = text.replace(SPAN_TOKEN_RE, (match, numStr) => {
                const index = Number(numStr);
                if (index < 0 || index >= spans.length) {
                    return match;
                }
                const repText = resolveSpan(index, 0);
                return repText === undefined ? match : repText;
            });
        }

        text = globals.converter._dispatch('unhashHTMLSpans.after', text, options, globals);
        return text;
    });
}
