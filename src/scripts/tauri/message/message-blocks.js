// @ts-check

// Elements of the HTML standard. Showdown puts any other tag inside a paragraph, and the parser closes it with the
// paragraph, so only these can hold content across a blank line.
const HTML_ELEMENTS = new Set(`a abbr acronym address applet area article aside audio b base basefont bdi bdo big blink
    blockquote body br button canvas caption center cite code col colgroup data datalist dd del details dfn dialog dir div
    dl dt em embed fieldset figcaption figure font footer form frame frameset h1 h2 h3 h4 h5 h6 head header hgroup hr html
    i iframe img input ins kbd label legend li link main map mark marquee math menu meta meter nav nobr noembed noframes
    noscript object ol optgroup option output p param picture plaintext pre progress q rb rp rt rtc ruby s samp script
    search section select slot small source span strike strong style sub summary sup svg table tbody td template textarea
    tfoot th thead time title tr track tt u ul var video wbr xmp`.split(/\s+/));
const VOID_ELEMENTS = new Set('area base basefont br col embed frame hr img input link meta param source track wbr'.split(' '));
const RAW_TEXT_ELEMENTS = new Set('iframe noembed noframes noscript plaintext script style textarea title xmp'.split(' '));
// Pure flow-container tags whose unclosed wrapper leaves inner blank-line paragraphs safe to format independently.
const STREAMING_CONTAINER_ELEMENTS = new Set(['div', 'section', 'article', 'main', 'aside', 'header', 'footer']);
/** @type {Map<string, RegExp>} */
const rawTextCloses = new Map();

const LINK_DEFINITION = /^ {0,3}\[[^\]]+\]:/m;
// Showdown's fences: the opening line holds the fence and at most an info word, and a line starting with the same
// fence closes it.
const OPENING_FENCE = / {0,3}(`{3,}|~{3,}) *[^\s`~]*(?=\n|$)/y;
const FENCE_INDENT = / {0,3}/y;
const BLANK_LINE = /[ \t]*(?=\n|$)/y;
// Indented, quoted and list item lines continue the block before them.
const CONTINUES_BLOCK = /[ \t>]|[*+-][ \t]|\d+[.)][ \t]/y;
// The self-closing slash does not close an HTML element.
const TAG_START = /<!--[\s\S]*?(?:-->|$)|<(\/?)([A-Za-z][\w:-]*)/g;
const TAG_TAIL = /(?:[^>"']|"[^"]*"|'[^']*')*>/y;
const LOOSE_OL_ITEM = /^(\d+)\. ([^\s#>*+-].*)$/;
const LOOSE_UL_ITEM = /^[*+-] ([^\s#>*+-].*)$/;
const LOOSE_ITEM_UNSAFE_BODY = /^(?:\d+[.)]\s|[-*_]{3,}\s*$)/;

/**
 * Checks whether a single block is a pure single-line loose ordered or unordered Markdown list
 * (items separated by `\n\n`, no HTML/fences/nested lines) whose items can be formatted and cached
 * independently with exact Showdown parity (`<ol>/<ul>` containing `<li><p>...</p></li>`).
 *
 * @param {string} block
 * @returns {{ listTag: 'ol' | 'ul'; startNum: number | null; items: string[] } | null}
 */
export function splitLooseListBlock(block) {
    if (!block.includes('\n\n') || block.includes('<') || block.includes('```') || block.includes('~~~') || block.includes('\r') || block.includes('\t')) {
        return null;
    }
    const rawItems = block.split('\n\n');
    if (rawItems.length < 2) {
        return null;
    }
    const first = rawItems[0];
    if (first === undefined || first.includes('\n')) {
        return null;
    }
    const olFirst = LOOSE_OL_ITEM.exec(first);
    /** @type {'ol' | 'ul'} */
    let listTag;
    /** @type {number | null} */
    let startNum = null;
    /** @type {RegExp} */
    let itemPattern;
    /** @type {string[]} */
    const items = [];
    if (olFirst && olFirst[1] && olFirst[2] && !LOOSE_ITEM_UNSAFE_BODY.test(olFirst[2])) {
        listTag = 'ol';
        startNum = Number(olFirst[1]);
        itemPattern = LOOSE_OL_ITEM;
        items.push(olFirst[2]);
    } else {
        const ulFirst = LOOSE_UL_ITEM.exec(first);
        if (!ulFirst || !ulFirst[1] || LOOSE_ITEM_UNSAFE_BODY.test(ulFirst[1])) {
            return null;
        }
        listTag = 'ul';
        itemPattern = LOOSE_UL_ITEM;
        items.push(ulFirst[1]);
    }
    for (let i = 1; i < rawItems.length; i++) {
        const raw = rawItems[i];
        if (raw === undefined || raw.includes('\n')) {
            return null;
        }
        const match = itemPattern.exec(raw);
        const body = listTag === 'ol' ? match?.[2] : match?.[1];
        if (!body || LOOSE_ITEM_UNSAFE_BODY.test(body)) {
            return null;
        }
        items.push(body);
    }
    return { listTag, startNum, items };
}

/**
 * Splits formatted message text into top-level blocks that format the same on their own as within the text. A block
 * ends at a blank line followed by a line that opens a block, outside code fences, HTML elements, comments, raw text
 * and the given spans. Link reference definitions apply to the whole text, which is then one block. The blocks
 * joined by line breaks are the text.
 *
 * @param {string} text
 * @param {Array<[number, number]>} spans Ranges, end exclusive, that no boundary may cut
 * @returns {string[]}
 */
export function splitMessageBlocks(text, spans) {
    if (!text.includes('\n') || LINK_DEFINITION.test(text)) {
        return [text];
    }
    const { starts, fences } = scanLines(text);
    if (!starts.length) return [text];
    const blocks = [];
    let from = 0;
    for (const start of outsideSpans(outsideHtml(text, starts, fences), spans)) {
        blocks.push(text.slice(from, start - 1));
        from = start;
    }
    blocks.push(text.slice(from));
    return blocks;
}

/**
 * Splits streaming message text into top-level blocks plus an optional trailing unclosed flow-container block
 * (e.g. an unclosed `<div data-day>...` wrapper) whose balanced inner paragraphs can be cached and formatted
 * independently without losing the surrounding wrapper.
 *
 * @param {string} text
 * @param {Array<[number, number]>} spans Ranges, end exclusive, that no boundary may cut
 * @returns {{
 *   blocks: string[];
 *   openContainer: {
 *     whole: string;
 *     head: string;
 *     openTags: string[];
 *     children: string[];
 *   } | null;
 * }}
 */
export function splitStreamingMessageBlocks(text, spans) {
    if (!text.includes('\n') || LINK_DEFINITION.test(text)) {
        return { blocks: [text], openContainer: null };
    }
    const { starts, fences } = scanLines(text);
    if (!starts.length) {
        return { blocks: [text], openContainer: null };
    }
    if (!text.includes('<')) {
        const blocks = [];
        let from = 0;
        for (const start of outsideSpans(starts, spans)) {
            blocks.push(text.slice(from, start - 1));
            from = start;
        }
        blocks.push(text.slice(from));
        return { blocks, openContainer: null };
    }

    const { topStarts: rawTopStarts, containerStarts, unclosed } = scanHtmlStates(text, starts, fences);
    const topStarts = outsideSpans(rawTopStarts, spans);
    const prefixBlocks = [];
    let from = 0;
    for (const start of topStarts) {
        prefixBlocks.push(text.slice(from, start - 1));
        from = start;
    }

    const deepestUnclosed = unclosed[unclosed.length - 1];
    if (deepestUnclosed && unclosed.every(item => STREAMING_CONTAINER_ELEMENTS.has(item.name))) {
        const targetDepth = unclosed.length;
        const targetTopId = deepestUnclosed.id;
        /** @type {number[]} */
        const candidateInnerStarts = [];
        for (const entry of containerStarts) {
            if (entry.start > from && entry.depth === targetDepth && entry.topId === targetTopId) {
                candidateInnerStarts.push(entry.start);
            }
        }
        const innerStarts = outsideSpans(candidateInnerStarts, spans);
        const firstInnerStart = innerStarts[0];
        if (firstInnerStart !== undefined) {
            const whole = text.slice(from);
            const head = text.slice(from, firstInnerStart - 1);
            /** @type {string[]} */
            const children = [];
            for (let i = 0; i < innerStarts.length; i++) {
                const start = innerStarts[i];
                const nextStart = innerStarts[i + 1];
                const end = nextStart !== undefined ? nextStart - 1 : text.length;
                children.push(text.slice(start, end));
            }
            return {
                blocks: prefixBlocks,
                openContainer: {
                    whole,
                    head,
                    openTags: unclosed.map(item => item.name),
                    children,
                },
            };
        }
    }

    prefixBlocks.push(text.slice(from));
    return { blocks: prefixBlocks, openContainer: null };
}

/**
 * Lines after a blank line that open a block outside fences, and the fenced ranges.
 * @param {string} text
 */
function scanLines(text) {
    /** @type {number[]} */
    const starts = [];
    /** @type {Array<[number, number]>} */
    const fences = [];
    let fence = '';
    let fenceStart = 0;
    let blank = false;
    for (let at = 0; at <= text.length;) {
        const newline = text.indexOf('\n', at);
        const end = newline === -1 ? text.length : newline;
        if (fence) {
            FENCE_INDENT.lastIndex = at;
            FENCE_INDENT.test(text);
            if (text.startsWith(fence, FENCE_INDENT.lastIndex)) {
                fences.push([fenceStart, end]);
                fence = '';
            }
            blank = false;
        } else {
            OPENING_FENCE.lastIndex = at;
            const opening = OPENING_FENCE.exec(text);
            BLANK_LINE.lastIndex = at;
            const lineBlank = !opening && BLANK_LINE.test(text);
            CONTINUES_BLOCK.lastIndex = at;
            if (blank && !lineBlank && (opening || !CONTINUES_BLOCK.test(text))) {
                starts.push(at);
            }
            if (opening) {
                fence = /** @type {string} */ (opening[1]);
                fenceStart = at;
            }
            blank = lineBlank;
        }
        at = end + 1;
    }
    if (fence) {
        fences.push([fenceStart, text.length]);
    }
    return { starts, fences };
}

/**
 * A broken quoted attribute can hide a valid later tag. After the first failed
 * tail, index all remaining suffixes once rather than retrying each '<' to EOF.
 * A quote skips to the result just after the next matching quote; zero means
 * there is no unquoted '>'.
 * @param {string} text
 * @param {number} from
 */
function indexTagEnds(text, from) {
    const ends = new Uint32Array(text.length - from + 1);
    let end = 0;
    let afterSingle = 0;
    let afterDouble = 0;
    for (let i = text.length - 1; i >= from; i--) {
        const next = end;
        switch (text[i]) {
            case '>': end = i + 1; break;
            case "'": end = afterSingle; afterSingle = next; break;
            case '"': end = afterDouble; afterDouble = next; break;
        }
        ends[i - from] = end;
    }
    return ends;
}

/**
 * Single-pass HTML tag stack scan recording top-level block starts, candidate starts inside open tags,
 * and the final unclosed HTML tag stack.
 * @param {string} text
 * @param {number[]} starts
 * @param {Array<[number, number]>} fences
 */
function scanHtmlStates(text, starts, fences) {
    /** @type {Array<{ name: string; id: number }>} */
    const open = [];
    let nextId = 0;
    let fenceIndex = 0;
    const lastClose = text.lastIndexOf('>');
    let indexedFrom = 0;
    /** @type {Uint32Array | undefined} */
    let ends;
    /** @param {number} from */
    const nextTag = from => {
        TAG_START.lastIndex = from;
        for (let tag; (tag = TAG_START.exec(text));) {
            const at = tag.index;
            let fence = fences[fenceIndex];
            while (fence && fence[1] <= at) fence = fences[++fenceIndex];
            if (fence && at >= fence[0]) {
                TAG_START.lastIndex = fence[1];
                continue;
            }
            const tail = TAG_START.lastIndex;
            if (!tag[2]) return { index: at, end: tail, name: '', closing: false };
            if (tail > lastClose) continue;
            TAG_TAIL.lastIndex = tail;
            if (!ends && !TAG_TAIL.test(text)) {
                indexedFrom = tail;
                ends = indexTagEnds(text, tail);
            }
            const end = ends ? ends[tail - indexedFrom] : TAG_TAIL.lastIndex;
            if (end) return { index: at, end, name: tag[2].toLowerCase(), closing: Boolean(tag[1]) };
        }
        return null;
    };
    /** @param {NonNullable<ReturnType<typeof nextTag>>} tag @returns {number} */
    const apply = ({ end, name, closing }) => {
        if (!name || !HTML_ELEMENTS.has(name) || VOID_ELEMENTS.has(name)) {
            return end;
        }
        if (closing) {
            for (let i = open.length - 1; i >= 0; i--) {
                if (open[i]?.name === name) {
                    open.length = i;
                    break;
                }
            }
        } else if (RAW_TEXT_ELEMENTS.has(name)) {
            return rawTextEnd(text, name, end);
        } else {
            open.push({ name, id: ++nextId });
        }
        return end;
    };

    /** @type {number[]} */
    const topStarts = [];
    /** @type {Array<{ start: number; depth: number; topId: number }>} */
    const containerStarts = [];
    let reach = 0;
    let tag = nextTag(0);
    for (const start of starts) {
        for (; tag && tag.index < start; tag = nextTag(reach)) {
            reach = apply(tag);
        }
        if (reach <= start) {
            const top = open[open.length - 1];
            if (!top) {
                topStarts.push(start);
            } else {
                containerStarts.push({ start, depth: open.length, topId: top.id });
            }
        }
    }
    // Finish scanning remaining tags to determine the true unclosed stack at end of text.
    for (; tag; tag = nextTag(reach)) {
        reach = apply(tag);
    }
    return { topStarts, containerStarts, unclosed: open };
}

/**
 * The block starts where no element, comment or raw text is open; tags inside fences are text.
 * @param {string} text
 * @param {number[]} starts
 * @param {Array<[number, number]>} fences
 */
function outsideHtml(text, starts, fences) {
    if (!text.includes('<')) return starts;
    return scanHtmlStates(text, starts, fences).topStarts;
}

/**
 * @param {string} text
 * @param {string} name
 * @param {number} from
 */
function rawTextEnd(text, name, from) {
    let close = rawTextCloses.get(name);
    if (!close) {
        close = new RegExp(`</${name}[\\s/>]`, 'gi');
        rawTextCloses.set(name, close);
    }
    close.lastIndex = from;
    const match = close.exec(text);
    const end = match ? text.indexOf('>', match.index) : -1;
    return end === -1 ? text.length : end + 1;
}

/**
 * The block starts whose separating line break no span covers.
 * @param {number[]} starts
 * @param {Array<[number, number]>} spans
 */
function outsideSpans(starts, spans = []) {
    if (!spans?.length) return starts;
    const sorted = spans.slice().sort((a, b) => a[0] - b[0]);
    let next = 0;
    let reach = -1;
    return starts.filter(start => {
        for (let span = sorted[next]; span && span[0] < start; span = sorted[++next]) {
            reach = Math.max(reach, span[1]);
        }
        return reach < start;
    });
}
