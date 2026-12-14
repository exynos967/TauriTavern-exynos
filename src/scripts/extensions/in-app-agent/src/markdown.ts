import { splitMessageBlocks } from '../../../tauri/message/message-blocks.js';

const MAX_STATIC_CACHE_ENTRIES = 256;
/** @type {WeakMap<(text: string) => string, Map<string, string>>} */
const staticMarkdownCaches = new WeakMap<(text: string) => string, Map<string, string>>();

function getStaticCache(convert: (text: string) => string): Map<string, string> {
    let cache = staticMarkdownCaches.get(convert);
    if (!cache) {
        cache = new Map();
        staticMarkdownCaches.set(convert, cache);
    }
    return cache;
}

/**
 * Renders completed static markdown in one pass with a bounded per-converter LRU cache,
 * avoiding block-splitting DOMParser amplification and preserving HTML across remounts.
 */
export function renderStaticMarkdown(convert: (text: string) => string, text: string): string {
    const cache = getStaticCache(convert);
    const cached = cache.get(text);
    if (cached !== undefined) {
        cache.delete(text);
        cache.set(text, cached);
        return cached;
    }
    const html = convert(text);
    if (cache.size >= MAX_STATIC_CACHE_ENTRIES) {
        const oldestKey = cache.keys().next().value;
        if (oldestKey !== undefined) {
            cache.delete(oldestKey);
        }
    }
    cache.set(text, html);
    return html;
}

/** Renders text by its top-level blocks; a block equal to the one in the same place of the previous text keeps its HTML. */
export function createMarkdownRenderer(convert: (text: string) => string): (text: string) => string {
    let blocks: string[] = [];
    let html: string[] = [];
    return text => {
        const next = splitMessageBlocks(text, []);
        html = next.map((block, index) => block === blocks[index] ? html[index]! : convert(block));
        blocks = next;
        return html.join('');
    };
}
