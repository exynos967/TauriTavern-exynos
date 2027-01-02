// @ts-check

import { moment } from '../../lib.js';
import { getScriptRuntime } from './script-runtime.js';
import { fixMarkdown, MARKDOWN_FIX_PAIRS, power_user } from '../power-user.js';
import {
    canUseNegativeLookbehind,
    copyText,
    countOccurrences,
    delay,
    escapeHtml,
    escapeRegex,
    isOdd,
    timestampToMoment,
} from '../utils.js';
import { getRegexedString, getRegexedStringBatchAsync, regex_placement } from '../extensions/regex/engine.js';
import { t } from '../i18n.js';
import { decodeStyleTags, encodeStyleTags } from '../chats.js';
import { ToolManager } from '../tool-calling.js';
import { prepareReasoningDisplay } from '../reasoning.js';
import { MessageFormatter } from '../message-formatter.js';
import { readLegacyToolInvocations } from '../tauritavern/tool-turn-projection.js';
import {
    collectMultilineQuoteSpans,
    extractTopLevelFencedCodeBlocks,
    restoreFencedCodePlaceholders,
    sanitizeMessageHtml,
    sanitizeMessageHtmlToFragment,
    wrapDialogueQuotesLinear,
} from '../tauri/message/linear-pipeline.js';
import { createBlockContent } from '../tauri/message/block-content.js';
import { splitLooseListBlock, splitMessageBlocks, splitStreamingMessageBlocks } from '../tauri/message/message-blocks.js';
import { writeStreamingMesTextPlan } from '../tauri/message/mes-text-write.js';
import { getCodeHighlightCoordinator } from '../tauri/perf/code-highlight-coordinator.js';
import { isAtChatEnd } from '../../tauri/main/adapters/chat-surface/chat-dom-adapter.js';

/**
 * @typedef {object} MessageFormattingContextBase
 * @property {string} ch_name
 * @property {boolean} isSystem
 * @property {boolean} isUser
 * @property {number} messageId
 * @property {boolean} isReasoning
 */

/**
 * @typedef {object} MessageFormattingInput
 * @property {string} sourceText
 * @property {string} text
 * @property {MessageFormattingContextBase} context
 * @property {{ placement: number; params: { characterOverride: string; isMarkdown: boolean; depth?: number } } | null} regex
 * @property {Record<string, any>} sanitizerOverrides
 */

/**
 * @typedef {object} FinalFormattedMessageCacheEntry
 * @property {any} message
 * @property {number} messageId
 * @property {number | undefined} depth
 * @property {string} text
 * @property {string} name
 * @property {boolean} isSystem
 * @property {boolean} isUser
 * @property {string} html
 */

/** @type {Int32Array | null} */
let nonSystemDepthByMesId = null;

// Hiding, reordering and switching chats can change regex depths without changing the length.
export function invalidateMessageDepths() {
    nonSystemDepthByMesId = null;
}

function rebuildNonSystemDepthByMesId() {
    const { chat } = getScriptRuntime();
    const depthByMesId = new Int32Array(chat.length);
    depthByMesId.fill(-1);

    let depth = 0;
    for (let id = chat.length - 1; id >= 0; id -= 1) {
        if (!chat[id].is_system) {
            depthByMesId[id] = depth;
            depth += 1;
        }
    }

    nonSystemDepthByMesId = depthByMesId;
}

/**
 * Returns the 0-based reverse depth of a non-system message in the current chat.
 * @param {number} messageId
 * @returns {number | undefined}
 */
export function getNonSystemDepth(messageId) {
    if (!Number.isInteger(messageId) || messageId < 0) {
        return undefined;
    }

    const { chat } = getScriptRuntime();
    if (!nonSystemDepthByMesId || nonSystemDepthByMesId.length !== chat.length) {
        rebuildNonSystemDepthByMesId();
    }

    const depth = nonSystemDepthByMesId?.[messageId];
    return depth !== undefined && depth >= 0 ? depth : undefined;
}

/**
 * @param {boolean} isUser
 * @param {number} messageId
 * @param {boolean} [isReasoning=false]
 */
function getMessageFormattingRegexContext(isUser, messageId, isReasoning = false) {
    const { chat } = getScriptRuntime();
    const numericMessageId = Number(messageId);
    const placement = isReasoning
        ? regex_placement.REASONING
        : (isUser
            ? regex_placement.USER_INPUT
            : (chat[numericMessageId]?.extra?.type === 'narrator'
                ? regex_placement.SLASH_COMMAND
                : regex_placement.AI_OUTPUT));

    return {
        placement,
        depth: getNonSystemDepth(numericMessageId),
    };
}

// Preparation and completion stay inside the formatter; callers only receive HTML.
/**
 * @param {string} mes
 * @param {string} ch_name
 * @param {boolean} isSystem
 * @param {boolean} isUser
 * @param {number} messageId
 * @param {Record<string, any>} [sanitizerOverrides={}]
 * @param {boolean} [isReasoning=false]
 * @returns {MessageFormattingInput | null}
 */
function prepareMessageFormatting(mes, ch_name, isSystem, isUser, messageId, sanitizerOverrides = {}, isReasoning = false) {
    if (!mes) return null;
    const rt = getScriptRuntime();
    if (Number(messageId) === 0 && !isSystem && !isUser && !isReasoning) {
        // Display substitution must not rewrite the saved greeting or its swipe.
        mes = rt.substituteParams(mes, { name2Override: ch_name });
    }
    const sourceText = mes;
    isSystem = isSystem && ch_name === rt.systemUserName;
    const promptBias = power_user.user_prompt_bias && rt.substituteParams(power_user.user_prompt_bias);
    if (!power_user.show_user_prompt_bias && ch_name && !isUser && !isSystem && promptBias && mes.startsWith(promptBias)) {
        mes = mes.slice(promptBias.length);
    }

    const context = { ch_name, isSystem, isUser, messageId, isReasoning };
    const { placement, depth } = getMessageFormattingRegexContext(isUser, messageId, isReasoning);
    /** @type {{ characterOverride: string; isMarkdown: boolean; depth?: number }} */
    const regexParams = { characterOverride: ch_name, isMarkdown: true };
    if (depth !== undefined) {
        regexParams.depth = depth;
    }
    const regex = isSystem ? null : {
        placement,
        params: regexParams,
    };
    if (regex) mes = MessageFormatter.runStage(MessageFormatter.stage.BEFORE_REGEX, mes, context);
    return { sourceText, text: mes, context, regex, sanitizerOverrides };
}

/**
 * Formats the message text into an HTML string using Markdown and other formatting.
 * @param {string} mes Message text
 * @param {string} ch_name Character name
 * @param {boolean} isSystem If the message was sent by the system
 * @param {boolean} isUser If the message was sent by the user
 * @param {number} messageId Message index in chat array
 * @param {Record<string, any>} [sanitizerOverrides] DOMPurify sanitizer option overrides
 * @param {boolean} [isReasoning] If the message is reasoning output
 * @returns {string} HTML string
 */
export function messageFormatting(mes, ch_name, isSystem, isUser, messageId, sanitizerOverrides = {}, isReasoning = false) {
    const input = prepareMessageFormatting(mes, ch_name, isSystem, isUser, messageId, sanitizerOverrides, isReasoning);
    const text = input?.regex
        ? getRegexedString(input.text, input.regex.placement, input.regex.params)
        : input?.text;
    return finishMessageFormatting(input, text);
}

/** @type {RegExp | null} */
let ENCODE_TAGS_GT_RE = null;
const CODE_AMP_RE = /<code(.*)>[\s\S]*?<\/code>/g;
let cachedCharNamePrefixKey = '';
/** @type {RegExp | null} */
let cachedCharNamePrefixRe = null;
/** @type {FinalFormattedMessageCacheEntry | null} */
let lastFinalFormattedMessage = null;
let messageFormattingCacheEpoch = 0;
/**
 * Bounded per-message formatted HTML cache keyed by `ChatMessage` identity so virtualized
 * chat scrolling does not re-run Showdown + DOMPurify on unchanged messages during remounts.
 * Automatically invalidated via WeakMap GC, epoch bumps, and config signature checks.
 * @type {WeakMap<object, { sig: string; html: string }>}
 */
export const formattedMessageHtmlCache = new WeakMap();
/** @type {Map<string, string>} */
const formattedTimestampCache = new Map();
const MAX_FORMATTED_TIMESTAMP_CACHE = 256;

export function invalidateMessageFormattingCache() {
    messageFormattingCacheEpoch += 1;
    lastFinalFormattedMessage = null;
}

/**
 * Stores the final formatted streaming output so the immediately following message render can reuse it.
 * @param {FinalFormattedMessageCacheEntry | null} entry
 */
export function setLastFinalFormattedMessage(entry) {
    lastFinalFormattedMessage = entry;
}

/** @param {string | number | Date | undefined} sendDate */
export function formatMessageTimestampCached(sendDate) {
    if (sendDate === undefined || sendDate === null || sendDate === '') {
        return '';
    }
    const key = `${moment.locale()}\0${typeof sendDate === 'string' ? sendDate : String(sendDate)}`;
    const cached = formattedTimestampCache.get(key);
    if (cached !== undefined) {
        return cached;
    }
    const momentDate = timestampToMoment(sendDate);
    const formatted = momentDate.isValid() ? momentDate.format('LL LT') : '';
    if (formattedTimestampCache.size >= MAX_FORMATTED_TIMESTAMP_CACHE) {
        formattedTimestampCache.clear();
    }
    formattedTimestampCache.set(key, formatted);
    return formatted;
}

/**
 * Builds a compact cache signature capturing all formatting-affecting settings and depth.
 * @param {number} messageId
 * @param {number | undefined} depth
 * @param {string} text
 * @param {string} name
 * @param {boolean} isSystem
 * @param {boolean} isUser
 * @param {boolean} [lazyImages=false]
 */
function buildMessageFormatCacheSignature(messageId, depth, text, name, isSystem, isUser, lazyImages = false) {
    return `${messageFormattingCacheEpoch}|${MessageFormatter.epoch}|${messageId}|${depth ?? -1}|${isSystem ? 1 : 0}|${isUser ? 1 : 0}|${lazyImages ? 1 : 0}|${power_user.encode_tags ? 1 : 0}|${power_user.auto_fix_generated_markdown ? 1 : 0}|${power_user.allow_name2_display ? 1 : 0}|${power_user.show_user_prompt_bias ? 1 : 0}|${power_user.user_prompt_bias || ''}|${power_user.reasoning?.prefix || ''}|${power_user.reasoning?.suffix || ''}|${name || ''}\0${text}`;
}

/** @type {Record<string, any>} */
const DEFAULT_MESSAGE_SANITIZE_CONFIG = Object.freeze({
    RETURN_DOM: false,
    RETURN_DOM_FRAGMENT: false,
    RETURN_TRUSTED_TYPE: false,
    MESSAGE_SANITIZE: true,
    ADD_TAGS: ['custom-style'],
});

/** @param {unknown} object */
function hasOwnKeys(object) {
    if (!object || typeof object !== 'object') {
        return false;
    }
    for (const key in object) {
        if (Object.prototype.hasOwnProperty.call(object, key)) {
            return true;
        }
    }
    return false;
}

/** @param {unknown} object */
function hasNonLazySanitizerOverrides(object) {
    if (!object || typeof object !== 'object') {
        return false;
    }
    for (const key in object) {
        if (Object.prototype.hasOwnProperty.call(object, key) && key !== 'MESSAGE_LAZY_IMAGES') {
            return true;
        }
    }
    return false;
}

/** @param {string} chName */
function getCharacterNamePrefixRegex(chName) {
    if (chName !== cachedCharNamePrefixKey || !cachedCharNamePrefixRe) {
        cachedCharNamePrefixKey = chName;
        cachedCharNamePrefixRe = new RegExp(`(^|\n)${escapeRegex(chName)}:`, 'g');
    }
    return cachedCharNamePrefixRe;
}

/**
 * Runs the pre-sanitization half of message formatting (hooks, code fence shielding, markdown,
 * dialogue quote wrapping, character name stripping) so string and DOM-fragment outputs share one pipeline.
 * @param {MessageFormattingInput} input
 * @param {string} [mes]
 */
function runPreSanitizeFormatting(input, mes = input.text) {
    const rt = getScriptRuntime();
    let text = mes ?? input.text;
    const { ch_name, isSystem, isUser } = input.context;
    const { sanitizerOverrides } = input;
    const hasOverrides = hasOwnKeys(sanitizerOverrides);
    rt.mesForShowdownParse = input.sourceText;
    if (!isSystem) text = MessageFormatter.runStage(MessageFormatter.stage.AFTER_REGEX, text, input.context);

    // Make sure reasoning strings are always shown, even if they include "<" or ">"
    const reasoningPrefix = power_user.reasoning.prefix;
    if (reasoningPrefix && reasoningPrefix.trim().length && text.includes(reasoningPrefix)) {
        text = text.replace(reasoningPrefix, escapeHtml(reasoningPrefix));
    }
    const reasoningSuffix = power_user.reasoning.suffix;
    if (reasoningSuffix && reasoningSuffix.trim().length && text.includes(reasoningSuffix)) {
        text = text.replace(reasoningSuffix, escapeHtml(reasoningSuffix));
    }

    /** @type {Array<{ language: string; code: string }>} */
    let shieldedCodeBlocks = [];
    if (!isSystem && !power_user.encode_tags && !hasNonLazySanitizerOverrides(sanitizerOverrides)) {
        const extracted = extractTopLevelFencedCodeBlocks(text);
        text = extracted.text;
        shieldedCodeBlocks = extracted.blocks;
    }

    if (power_user.auto_fix_generated_markdown) {
        text = fixMarkdown(text, true);
    }

    if (!isSystem && power_user.encode_tags) {
        if (canUseNegativeLookbehind()) {
            ENCODE_TAGS_GT_RE ??= new RegExp('(?<!^|\\n\\s*)>', 'g');
            ENCODE_TAGS_GT_RE.lastIndex = 0;
            text = text.replaceAll('<', '&lt;').replace(ENCODE_TAGS_GT_RE, '&gt;');
        } else {
            text = text.replaceAll('<', '&lt;').replaceAll('>', '&gt;');
        }
    }

    if (!isSystem) {
        text = wrapDialogueQuotesLinear(text, { protectHtmlTags: !power_user.encode_tags });

        if (text.includes('\\begin{align*}')) {
            text = text.replaceAll('\\begin{align*}', '$$');
        }
        if (text.includes('\\end{align*}')) {
            text = text.replaceAll('\\end{align*}', '$$');
        }
        text = rt.converter.makeHtml(text);
        if (text.includes('\u0000')) {
            text = text.replaceAll('\u0000', '\n');
        }
        text = text.trim();

        if (text.includes('<code')) {
            CODE_AMP_RE.lastIndex = 0;
            text = text.replace(CODE_AMP_RE, function (match) {
                return match.replace(/&amp;/g, '&');
            });
        }

        if (shieldedCodeBlocks.length > 0 && MessageFormatter.hasHooks(MessageFormatter.stage.AFTER_MARKDOWN)) {
            text = restoreFencedCodePlaceholders(text, shieldedCodeBlocks, { prefixClasses: false });
            shieldedCodeBlocks = [];
        }

        text = MessageFormatter.runStage(MessageFormatter.stage.AFTER_MARKDOWN, text, input.context);
    }

    if (!power_user.allow_name2_display && ch_name && !isUser && !isSystem) {
        const nameRegex = getCharacterNamePrefixRegex(ch_name);
        nameRegex.lastIndex = 0;
        text = text.replace(nameRegex, '$1');
    }

    const config = hasOverrides
        ? { ...DEFAULT_MESSAGE_SANITIZE_CONFIG, ...sanitizerOverrides }
        : DEFAULT_MESSAGE_SANITIZE_CONFIG;
    text = encodeStyleTags(text);
    return { text, config, shieldedCodeBlocks };
}

/**
 * @param {MessageFormattingInput | null} input
 * @param {string} [mes]
 * @returns {string}
 */
function finishMessageFormatting(input, mes = input?.text) {
    if (!input) return '';
    return finishPreparedHtml(runPreSanitizeFormatting(input, mes));
}

/** @param {ReturnType<typeof runPreSanitizeFormatting>} prepared */
function finishPreparedHtml({ text: encoded, config, shieldedCodeBlocks }) {
    let text = sanitizeMessageHtml(encoded, /** @type {any} */ (config));
    text = decodeStyleTags(text, { prefix: '.mes_text ' });

    if (shieldedCodeBlocks.length > 0) {
        text = restoreFencedCodePlaceholders(text, shieldedCodeBlocks, { prefixClasses: true });
    }

    return text;
}

/**
 * Formats one streaming block directly to a sanitized DocumentFragment when possible, avoiding the
 * `container.innerHTML` serialize + re-parse roundtrip. Falls back to an HTML string when fast-path
 * prose, style decoding, or fenced code restoration applies.
 * @param {ReturnType<typeof runPreSanitizeFormatting>} prepared
 * @returns {{ html: string | null; fragment: DocumentFragment | null }}
 */
function finishStreamingBlockOutput(prepared) {
    const { text: encoded, config, shieldedCodeBlocks } = prepared;
    if (shieldedCodeBlocks.length === 0 && !encoded.includes('<custom-style>')) {
        const fragment = sanitizeMessageHtmlToFragment(encoded, /** @type {any} */ (config));
        if (fragment) {
            return { html: null, fragment };
        }
    }
    return { html: finishPreparedHtml(prepared), fragment: null };
}

/**
 * Verifies that `headHtml` ends with the exact closing tags automatically inserted for `openTags`
 * in reverse nesting order, splitting it into `{ openPrefixHtml, closeSuffixHtml }`.
 * Returns `null` if sanitization altered the wrapper structure so callers safely fall back.
 * @param {string} headHtml
 * @param {string[]} openTags
 */
function splitSanitizedOpenContainer(headHtml, openTags) {
    let cursor = headHtml.length;
    for (let i = openTags.length - 1; i >= 0; i--) {
        const closing = `</${openTags[i]}>`;
        if (cursor < closing.length || !headHtml.endsWith(closing, cursor)) {
            return null;
        }
        cursor -= closing.length;
    }
    return {
        headHtml,
        openPrefixHtml: headHtml.slice(0, cursor),
        closeSuffixHtml: headHtml.slice(cursor),
        openTags,
    };
}

/**
 * The ranges that a whole-text pass of finishMessageFormatting reads across lines, end exclusive.
 * @param {string} text
 * @returns {Array<[number, number]>}
 */
function getMessageFormattingSpans(text) {
    /** @type {Array<[number, number]>} */
    const spans = [];
    if (!text.includes('\n')) return spans;
    /** @param {RegExp} regex */
    const add = regex => {
        for (const match of text.matchAll(regex)) {
            if (match[0].includes('\n') && match.index !== undefined) {
                spans.push([match.index, match.index + match[0].length]);
            }
        }
    };
    if (power_user.auto_fix_generated_markdown) add(MARKDOWN_FIX_PAIRS);
    if (!power_user.encode_tags) {
        // The first '>' closes the entire angle span, even if it contains another '<'.
        // A partial stream without a closing '>' must not rescan the suffix at every '<'.
        for (let start = text.indexOf('<'); start !== -1;) {
            const end = text.indexOf('>', start + 1);
            if (end === -1) break;
            if (text.slice(start, end).includes('\n')) spans.push([start, end + 1]);
            start = text.indexOf('<', end + 1);
        }
    }
    collectMultilineQuoteSpans(text, spans);
    // Only the first occurrence of a reasoning string is escaped.
    for (const reasoningString of [power_user.reasoning.prefix, power_user.reasoning.suffix]) {
        const first = reasoningString?.trim() ? text.indexOf(reasoningString) : -1;
        if (first !== -1) spans.push([first, text.lastIndexOf(reasoningString) + reasoningString.length]);
    }
    return spans;
}

/**
 * Formats a loose single-line list item body into `<li><p>...</p></li>` when Showdown produces
 * a single paragraph matching loose-list parity; returns `null` to trigger whole-block fallback.
 * @param {MessageFormattingInput} input
 * @param {string} body
 * @returns {string | null}
 */
function formatLooseListItemHtml(input, body) {
    const inner = finishMessageFormatting(input, body);
    if (!inner.startsWith('<p>') || !inner.endsWith('</p>') || inner.indexOf('</p>') !== inner.length - 4) {
        return null;
    }
    return `<li>${inner}</li>`;
}

/**
 * Checks whether a block is safe to split as a loose list under current formatting settings.
 * @param {MessageFormattingInput} input
 * @param {string} block
 * @param {Array<[number, number]>} spans
 */
function trySplitLooseListForStreaming(input, block, spans) {
    if (input.context.isSystem || power_user.encode_tags || spans.length > 0) {
        return null;
    }
    const reasoningPrefix = power_user.reasoning.prefix?.trim();
    if (reasoningPrefix && block.includes(reasoningPrefix)) {
        return null;
    }
    const reasoningSuffix = power_user.reasoning.suffix?.trim();
    if (reasoningSuffix && block.includes(reasoningSuffix)) {
        return null;
    }
    return splitLooseListBlock(block);
}

/**
 * Formats successive versions of one streaming message as top-level blocks. Joined by line breaks, the blocks are the
 * message's messageFormatting HTML, except that showdown numbers repeated heading ids per block. An unchanged block
 * keeps its HTML. Display hooks receive whole messages, so with any registered the message is one block.
 * @returns {(...args: Parameters<typeof messageFormatting>) => string[]}
 */
export function createStreamingMessageFormatter() {
    let hookEpoch = MessageFormatter.epoch;
    /** @type {string | null} */
    let lastMes = null;
    /** @type {string[]} */
    let lastBlocks = [];
    /** @type {Map<string, string>} */
    let held = new Map();
    /** @type {Map<string, string | null>} */
    let heldListItems = new Map();
    /** @type {Map<string, ReturnType<typeof splitSanitizedOpenContainer>>} */
    let heldContainers = new Map();
    return (mes, ch_name, isSystem, isUser, messageId, sanitizerOverrides = {}, isReasoning = false) => {
        if (hookEpoch !== MessageFormatter.epoch) {
            hookEpoch = MessageFormatter.epoch;
            lastMes = null;
            held.clear();
            heldListItems.clear();
            heldContainers.clear();
        }
        if (mes === lastMes) {
            return lastBlocks;
        }
        const input = prepareMessageFormatting(mes, ch_name, isSystem, isUser, messageId, sanitizerOverrides, isReasoning);
        const text = input?.regex ? getRegexedString(input.text, input.regex.placement, input.regex.params) : input?.text;
        const resolvedText = text ?? '';
        const hasHooks = MessageFormatter.hasHooks(MessageFormatter.stage.AFTER_REGEX)
            || MessageFormatter.hasHooks(MessageFormatter.stage.AFTER_MARKDOWN);
        const hasOverrides = Boolean(input && hasOwnKeys(input.sanitizerOverrides));
        if (!input) {
            lastBlocks = [];
            held = new Map();
            heldListItems = new Map();
            heldContainers = new Map();
            lastMes = mes;
            return lastBlocks;
        }
        if (hasHooks || hasOverrides) {
            const blocks = hasHooks ? [resolvedText] : splitMessageBlocks(resolvedText, getMessageFormattingSpans(resolvedText));
            /** @type {Map<string, string>} */
            const next = new Map();
            lastBlocks = blocks.map(block => {
                const html = held.get(block) ?? finishMessageFormatting(input, block);
                next.set(block, html);
                return html;
            });
            held = next;
            heldListItems = new Map();
            heldContainers = new Map();
            lastMes = mes;
            return lastBlocks;
        }

        const spans = getMessageFormattingSpans(resolvedText);
        const split = splitStreamingMessageBlocks(resolvedText, spans);
        /** @type {Map<string, string>} */
        const next = new Map();
        /** @type {Map<string, string | null>} */
        const nextListItems = new Map();
        /** @type {Map<string, ReturnType<typeof splitSanitizedOpenContainer>>} */
        const nextContainers = new Map();

        /** @param {string} block */
        const formatTopBlock = (block) => {
            const cached = held.get(block);
            if (cached !== undefined) {
                next.set(block, cached);
                return cached;
            }
            const looseList = trySplitLooseListForStreaming(input, block, spans);
            if (looseList) {
                /** @type {string[]} */
                const itemHtmls = [];
                let allOk = true;
                for (const item of looseList.items) {
                    let li = heldListItems.get(item);
                    if (li === undefined) {
                        li = formatLooseListItemHtml(input, item);
                    }
                    nextListItems.set(item, li);
                    if (li === null) {
                        allOk = false;
                        break;
                    }
                    itemHtmls.push(li);
                }
                if (allOk) {
                    const openTag = looseList.listTag === 'ol' && looseList.startNum !== null && looseList.startNum !== 1
                        ? `<ol start="${looseList.startNum}">`
                        : `<${looseList.listTag}>`;
                    const html = `${openTag}\n${itemHtmls.join('\n')}\n</${looseList.listTag}>`;
                    next.set(block, html);
                    return html;
                }
            }
            const html = finishMessageFormatting(input, block);
            next.set(block, html);
            return html;
        };

        const result = split.blocks.map(formatTopBlock);

        if (split.openContainer) {
            const { whole, head, openTags, children } = split.openContainer;
            const headKey = `${openTags.join('/')}\0${head}`;
            let parsedHead = heldContainers.get(headKey);
            if (parsedHead === undefined) {
                parsedHead = splitSanitizedOpenContainer(finishMessageFormatting(input, head), openTags);
            }
            nextContainers.set(headKey, parsedHead);
            if (parsedHead) {
                const childHtmls = children.map(child => {
                    const html = held.get(child) ?? finishMessageFormatting(input, child);
                    next.set(child, html);
                    return html;
                });
                result.push(`${parsedHead.openPrefixHtml}\n${childHtmls.join('\n')}${parsedHead.closeSuffixHtml}`);
            } else {
                const html = held.get(whole) ?? finishMessageFormatting(input, whole);
                next.set(whole, html);
                result.push(html);
            }
        }

        held = next;
        heldListItems = nextListItems;
        heldContainers = nextContainers;
        lastBlocks = result;
        lastMes = mes;
        return lastBlocks;
    };
}

/**
 * Run whole-message hooks and sanitization before deciding what DOM can be reused.
 * Only independent prose paragraphs with inline formatting may be parsed apart.
 * @param {MessageFormattingInput} input
 * @param {string} text
 * @returns {import('../tauri/message/block-content.js').StreamingBlockPlan}
 */
function formatHookedStream(input, text) {
    const prepared = runPreSanitizeFormatting(input, text);
    if (!hasOwnKeys(input.sanitizerOverrides) && prepared.text.includes('</p>\n<p>')) {
        const paragraphs = prepared.text.split('\n');
        if (paragraphs.every(p => p.startsWith('<p>') && p.endsWith('</p>')
            && !/<(?!\/?(?:em|strong|q|del|u|b|i|s)>|br>)/.test(p.slice(3, -4)))) {
            const sanitized = finishPreparedHtml(prepared);
            if (sanitized !== prepared.text) {
                return { blocks: [{ key: text, html: sanitized, resolve: null }], openContainer: null };
            }
            return {
                renderedParagraphs: true,
                blocks: paragraphs.map(html => ({ key: html, html, resolve: null })),
                openContainer: null,
            };
        }
    }
    // A fragment is consumed by the first write. Re-sanitize on remount
    // without invoking stateful display hooks a second time.
    return {
        blocks: [{ key: text, html: null, resolve: () => finishStreamingBlockOutput(prepared) }],
        openContainer: null,
    };
}

/**
 * Formats successive versions of one streaming message (body or reasoning) into a structured
 * incremental block plan supporting open HTML flow containers, loose lists, and single-parse
 * sanitized DOM fragments.
 * @returns {(...args: Parameters<typeof messageFormatting>) => import('../tauri/message/block-content.js').StreamingBlockPlan}
 */
export function createStreamingBlockPlanFormatter() {
    let hookEpoch = MessageFormatter.epoch;
    /** @type {string | null} */
    let lastHookText = null;
    /** @type {string | null} */
    let lastMes = null;
    /** @type {import('../tauri/message/block-content.js').StreamingBlockPlan | null} */
    let lastPlan = null;
    /** @type {Map<string, string>} */
    let heldHtml = new Map();
    /** @type {Set<string>} */
    let heldFragments = new Set();
    /** @type {Map<string, string | null>} */
    let heldListItems = new Map();
    /** @type {Map<string, ReturnType<typeof splitSanitizedOpenContainer>>} */
    let heldContainers = new Map();

    return (mes, ch_name, isSystem, isUser, messageId, sanitizerOverrides = {}, isReasoning = false) => {
        if (hookEpoch !== MessageFormatter.epoch) {
            hookEpoch = MessageFormatter.epoch;
            lastPlan = null;
            lastHookText = null;
            heldHtml = new Map();
            heldFragments = new Set();
            heldListItems = new Map();
            heldContainers = new Map();
        }
        if (mes === lastMes && lastPlan !== null) {
            return lastPlan;
        }
        const input = prepareMessageFormatting(mes, ch_name, isSystem, isUser, messageId, sanitizerOverrides, isReasoning);
        if (!input) {
            lastMes = mes;
            lastHookText = null;
            heldHtml = new Map();
            heldFragments = new Set();
            heldListItems = new Map();
            heldContainers = new Map();
            lastPlan = { blocks: [], openContainer: null };
            return lastPlan;
        }

        const regexedText = input.regex
            ? getRegexedString(input.text, input.regex.placement, input.regex.params)
            : input.text;
        const resolvedText = regexedText ?? '';
        const hasHooks = MessageFormatter.hasHooks(MessageFormatter.stage.AFTER_REGEX)
            || MessageFormatter.hasHooks(MessageFormatter.stage.AFTER_MARKDOWN);
        if (hasHooks) {
            if (lastHookText !== resolvedText || !lastPlan) {
                lastPlan = formatHookedStream(input, resolvedText);
                lastPlan.hookEpoch = hookEpoch;
                lastHookText = resolvedText;
            }
            lastMes = mes;
            return lastPlan;
        }
        const hasOverrides = hasOwnKeys(input.sanitizerOverrides);
        const spans = getMessageFormattingSpans(resolvedText);
        const split = hasOverrides
            ? { blocks: splitMessageBlocks(resolvedText, spans), openContainer: null }
            : splitStreamingMessageBlocks(resolvedText, spans);

        /** @type {Map<string, string>} */
        const nextHtml = new Map();
        /** @type {Set<string>} */
        const nextFragments = new Set();
        /** @type {Map<string, string | null>} */
        const nextListItems = new Map();
        /** @type {Map<string, ReturnType<typeof splitSanitizedOpenContainer>>} */
        const nextContainers = new Map();

        /** @param {string} rawBlock */
        const makeBlockEntry = (rawBlock) => {
            const cached = heldHtml.get(rawBlock);
            if (cached !== undefined) {
                nextHtml.set(rawBlock, cached);
                return { key: rawBlock, html: cached, resolve: null };
            }
            const resolvedBeforeAsFragment = heldFragments.has(rawBlock);
            if (resolvedBeforeAsFragment) {
                nextFragments.add(rawBlock);
            }
            return {
                key: rawBlock,
                html: null,
                resolve() {
                    const cachedNow = nextHtml.get(rawBlock);
                    if (cachedNow !== undefined) {
                        return { html: cachedNow, fragment: null };
                    }
                    // If a previously fragment-resolved block must be materialized again (e.g. after
                    // external DOM tampering or a detached remount), promote it into `nextHtml` so
                    // further fallback frames never re-run Markdown + DOMPurify for unchanged blocks.
                    if (resolvedBeforeAsFragment) {
                        const html = finishMessageFormatting(input, rawBlock);
                        nextHtml.set(rawBlock, html);
                        nextFragments.delete(rawBlock);
                        return { html, fragment: null };
                    }
                    const output = finishStreamingBlockOutput(runPreSanitizeFormatting(input, rawBlock));
                    if (output.html !== null) {
                        nextHtml.set(rawBlock, output.html);
                    } else if (output.fragment !== null) {
                        nextFragments.add(rawBlock);
                    }
                    return output;
                },
            };
        };

        /** @type {import('../tauri/message/block-content.js').StreamingOpenContainerPlan | null} */
        let openContainer = null;
        const topBlocksRaw = split.blocks.slice();

        // When no trailing HTML open container exists, check if the trailing block is a loose
        // Markdown list so each <li> is cached and morphed incrementally inside the single <ol>/<ul>.
        if (!split.openContainer && !hasOverrides && topBlocksRaw.length > 0) {
            const lastRaw = topBlocksRaw[topBlocksRaw.length - 1];
            const looseList = lastRaw !== undefined ? trySplitLooseListForStreaming(input, lastRaw, spans) : null;
            if (looseList) {
                /** @type {import('../tauri/message/block-content.js').StreamingBlockEntry[]} */
                const listEntries = [];
                let allOk = true;
                for (const item of looseList.items) {
                    const cachedLi = heldListItems.get(item);
                    if (cachedLi === null) {
                        allOk = false;
                        break;
                    }
                    if (cachedLi !== undefined) {
                        nextListItems.set(item, cachedLi);
                        listEntries.push({ key: item, html: cachedLi, resolve: null });
                    } else {
                        const li = formatLooseListItemHtml(input, item);
                        nextListItems.set(item, li);
                        if (li === null) {
                            allOk = false;
                            break;
                        }
                        listEntries.push({ key: item, html: li, resolve: null });
                    }
                }
                if (allOk) {
                    topBlocksRaw.pop();
                    const openTag = looseList.listTag === 'ol' && looseList.startNum !== null && looseList.startNum !== 1
                        ? `<ol start="${looseList.startNum}">`
                        : `<${looseList.listTag}>`;
                    openContainer = {
                        headKey: `list:${openTag}`,
                        headHtml: `${openTag}</${looseList.listTag}>`,
                        openTags: [looseList.listTag],
                        children: listEntries,
                    };
                }
            }
        }

        const topEntries = topBlocksRaw.map(makeBlockEntry);

        if (split.openContainer) {
            const { whole, head, openTags, children } = split.openContainer;
            const headKey = `${openTags.join('/')}\0${head}`;
            let parsedHead = heldContainers.get(headKey);
            if (parsedHead === undefined) {
                parsedHead = splitSanitizedOpenContainer(finishMessageFormatting(input, head), openTags);
            }
            nextContainers.set(headKey, parsedHead);
            if (parsedHead) {
                openContainer = {
                    headKey,
                    headHtml: parsedHead.headHtml,
                    openTags,
                    children: children.map(makeBlockEntry),
                };
            } else {
                topEntries.push(makeBlockEntry(whole));
            }
        }

        lastMes = mes;
        heldHtml = nextHtml;
        heldFragments = nextFragments;
        heldListItems = nextListItems;
        heldContainers = nextContainers;
        lastPlan = { blocks: topEntries, openContainer };
        return lastPlan;
    };
}

/**
 * Creates the writer of one streaming message's preview. Each write formats a version of the message text with
 * block-level caching (including balanced paragraphs inside an unclosed outer flow container and loose lists)
 * and writes only changed blocks into `.mes_text` using single-parse sanitized fragments when available.
 * @returns {(messageId: number, text: string) => void}
 */
export function createStreamingMesTextWriter() {
    const formatPlan = createStreamingBlockPlanFormatter();
    const content = createBlockContent();

    return (messageId, text) => {
        const rt = getScriptRuntime();
        const element = rt.chatSurface.getMessageElement(messageId);
        if (!element) {
            return;
        }
        const { name, is_system, is_user } = rt.chat[messageId];
        const plan = formatPlan(text, name, is_system, is_user, messageId);
        writeStreamingMesTextPlan(element, content, plan, {
            fadeIn: power_user.stream_fade_in,
        });
    };
}

/**
 * Closes the emphasis, quotes and code fences a streaming text leaves open, so its preview renders them closed.
 * @param {string} text Display text of an unfinished reply.
 * @returns {string}
 */
export function balanceStreamingMarkup(text) {
    for (const mark of ['*', '"', '```', '~~~']) {
        if (isOdd(countOccurrences(text, mark))) {
            text = text.trimEnd() + (mark.length > 1 ? '\n' : '') + mark;
        }
    }
    return text;
}

/**
 * Creates an Image element for the given API/model icon.
 * The image references the matching SVG file from `/img/` and includes a tooltip with API and model info.
 * The caller is responsible for appending the image to the DOM and optionally calling `SVGInject` on it.
 *
 * @param {string} apiName - API identifier matching an SVG file in /img/ (e.g. 'openai', 'openrouter', 'claude')
 * @param {string} [modelName=''] - Model name shown in the tooltip
 * @returns {HTMLImageElement} The image element (not yet in the DOM)
 */
export function createModelIcon(apiName, modelName = '') {
    const image = new Image();
    image.classList.add('icon-svg');
    image.src = `/img/${apiName}.svg`;
    image.title = modelName ? `${apiName} - ${modelName}` : apiName;
    return image;
}

/**
 * Adds copy buttons to highlighted code blocks within a message element.
 * @param {HTMLElement | any} messageElement
 */
export function addCopyToCodeBlocks(messageElement) {
    const $ = /** @type {any} */ (globalThis).$;
    const toastr = /** @type {any} */ (globalThis).toastr;
    const coordinator = getCodeHighlightCoordinator();
    const codeBlocks = $(messageElement).find('pre code');
    for (let i = 0; i < codeBlocks.length; i++) {
        const codeBlock = codeBlocks.get(i);
        if (!codeBlock || !(codeBlock instanceof HTMLElement)) {
            continue;
        }
        // Skip code blocks already hidden and claimed by interactive HTML preview.
        if (codeBlock.parentElement?.hidden === true) {
            continue;
        }

        if (codeBlock.querySelector('.code-copy')) {
            continue;
        }

        const ensureCopyButton = () => {
            if (codeBlock.querySelector('.code-copy')) {
                return;
            }

            const copyButton = document.createElement('i');
            copyButton.classList.add('fa-solid', 'fa-copy', 'code-copy', 'interactable');
            copyButton.title = t`Copy code`;
            copyButton.dataset.i18n = '[title]Copy code';
            codeBlock.appendChild(copyButton);
            copyButton.addEventListener('click', async function (e) {
                e.stopPropagation();
                const text = codeBlock.textContent ?? '';
                await copyText(text);
                toastr.info(t`Copied!`, '', { timeOut: 2000 });
            });
        };

        if (codeBlock.classList.contains('hljs') || codeBlock.dataset.ttHljsState === 'done') {
            ensureCopyButton();
            continue;
        }

        coordinator.request(codeBlock, { afterHighlight: ensureCopyButton });
    }
}

/**
 * @param {Record<string, any>} message
 * @param {number} messageId
 * @returns {string | null}
 */
function getToolMessageHTML(message, messageId) {
    if (message.role !== 'tool') {
        return null;
    }

    const { chat } = getScriptRuntime();
    for (let index = messageId - 1; index >= 0; index--) {
        const calls = chat[index]?.tool_calls;
        const call = Array.isArray(calls) && calls.find((/** @type {any} */ item) => item.id === message.tool_call_id);
        if (call) {
            return ToolManager.formatToolInvocationMessage([{
                ...call,
                result: message.extra?.display_text ?? message.mes,
            }]);
        }
    }
    return null;
}

/**
 * The message owns its display source and sanitizer policy in both execution modes.
 * @param {Record<string, any>} message
 * @param {number} messageId
 * @returns {[string, string, boolean, boolean, number, Record<string, any>]}
 */
function getMessageFormattingArgs(message, messageId) {
    const { chat, systemUserName } = getScriptRuntime();
    const isToolFloor = message.is_system === true
        && message.is_user !== true
        && Array.isArray(message.extra?.tool_invocations);
    const text = isToolFloor
        ? ToolManager.formatToolInvocationMessage(readLegacyToolInvocations(message, messageId).invocations ?? [])
        : (message.extra?.display_text || message.mes);
    /** @type {Record<string, any>} */
    const sanitizerOverrides = {};
    if (message.extra?.uses_system_ui) {
        sanitizerOverrides.MESSAGE_ALLOW_SYSTEM_UI = true;
    }
    if (!isAtChatEnd(messageId, chat.length - 1)) {
        sanitizerOverrides.MESSAGE_LAZY_IMAGES = true;
    }
    return [
        text,
        isToolFloor ? systemUserName : message.name,
        isToolFloor || message.is_system,
        message.is_user,
        messageId,
        sanitizerOverrides,
    ];
}

/**
 * @param {Record<string, any>} message
 * @param {{ messageId?: number }} [options]
 * @returns {string}
 */
export function getMessageTextHTML(message, { messageId } = {}) {
    const resolvedMessageId = messageId ?? getScriptRuntime().chat.indexOf(message);
    const toolHtml = getToolMessageHTML(message, resolvedMessageId);
    if (toolHtml !== null) {
        return toolHtml;
    }
    const args = getMessageFormattingArgs(message, resolvedMessageId);
    const lazyImages = Boolean(args[5]?.MESSAGE_LAZY_IMAGES);
    const depth = getNonSystemDepth(resolvedMessageId);
    const cached = lastFinalFormattedMessage;
    if (
        cached
        && !lazyImages
        && cached.message === message
        && cached.messageId === resolvedMessageId
        && cached.depth === depth
        && cached.text === args[0]
        && cached.name === args[1]
        && Boolean(cached.isSystem) === Boolean(args[2])
        && Boolean(cached.isUser) === Boolean(args[3])
    ) {
        lastFinalFormattedMessage = null;
        return cached.html;
    }
    const text = args[0];
    const canCache = Boolean(message && typeof message === 'object')
        && typeof text === 'string'
        && !text.includes('{{')
        && !hasNonLazySanitizerOverrides(args[5])
        && !MessageFormatter.hasAnyHooks();
    let cacheSig = '';
    if (canCache) {
        cacheSig = buildMessageFormatCacheSignature(resolvedMessageId, depth, text, args[1], Boolean(args[2]), Boolean(args[3]), lazyImages);
        const entry = formattedMessageHtmlCache.get(message);
        if (entry && entry.sig === cacheSig) {
            return entry.html;
        }
    }
    const html = messageFormatting(...args);
    if (canCache) {
        formattedMessageHtmlCache.set(message, { sig: cacheSig, html });
    }
    return html;
}

/**
 * Batch formatting uses the same preparation and completion as messageFormatting.
 * Regex execution stays asynchronous only when no `BEFORE_REGEX` hook is registered;
 * otherwise each message runs synchronously end-to-end so hooks carrying per-turn or
 * microtask-scoped state across stages never lose it across an `await` or interleave.
 * @param {{ messages: any[]; messageIds: number[]; detailIds?: number[]; isCurrent: () => boolean }} input
 * @returns {Promise<Map<number, { messageHtml: string; preparedReasoning?: ReturnType<typeof prepareReasoningDisplay> }>>}
 */
export async function prepareMessageContent({ messages, messageIds, detailIds = messageIds, isCurrent }) {
    const startEpoch = MessageFormatter.epoch;
    /** @type {Map<number, { messageHtml: string; preparedReasoning?: ReturnType<typeof prepareReasoningDisplay> }>} */
    const results = new Map();
    let start = performance.now();
    const shouldStop = () => !isCurrent() || MessageFormatter.epoch !== startEpoch;
    /**
     * @template T
     * @param {T[]} items
     * @param {(item: T) => void} prepare
     */
    async function prepareEach(items, prepare) {
        for (const item of items) {
            if (shouldStop()) return;
            prepare(item);
            if (performance.now() - start > 8) {
                await delay(0);
                start = performance.now();
            }
        }
    }

    if (MessageFormatter.hasHooks(MessageFormatter.stage.BEFORE_REGEX)) {
        await prepareEach(messageIds, messageId => {
            const message = messages[messageId];
            if (!message) return;
            const messageHtml = getToolMessageHTML(message, messageId)
                ?? messageFormatting(...getMessageFormattingArgs(message, messageId));
            results.set(messageId, { messageHtml });
        });
    } else {
        const entries = messageIds.map(messageId => {
            const message = messages[messageId];
            const html = getToolMessageHTML(message, messageId);
            const input = html === null ? prepareMessageFormatting(...getMessageFormattingArgs(message, messageId)) : null;
            const capturedDepth = input?.regex ? input.regex.params.depth : getNonSystemDepth(messageId);
            return { messageId, message, html, input, capturedDepth };
        });
        const requests = entries
            .filter(entry => Boolean(entry.input?.regex))
            .map(({ input }) => {
                const resolvedInput = /** @type {MessageFormattingInput} */ (input);
                const resolvedRegex = /** @type {NonNullable<MessageFormattingInput['regex']>} */ (resolvedInput.regex);
                return { rawString: resolvedInput.text, ...resolvedRegex };
            });
        const texts = await getRegexedStringBatchAsync(requests);
        let regexIndex = 0;

        await prepareEach(entries, ({ messageId, message, html, input, capturedDepth }) => {
            const messageHtml = html ?? finishMessageFormatting(input, input?.regex ? texts[regexIndex++] : input?.text);
            if (
                html === null
                && input
                && message
                && messages[messageId] === message
                && typeof message === 'object'
                && typeof input.sourceText === 'string'
                && !input.sourceText.includes('{{')
                && !hasNonLazySanitizerOverrides(input.sanitizerOverrides)
                && !MessageFormatter.hasAnyHooks()
            ) {
                const { ch_name, isSystem, isUser } = input.context;
                const sig = buildMessageFormatCacheSignature(messageId, capturedDepth, input.sourceText, ch_name, Boolean(isSystem), Boolean(isUser), Boolean(input.sanitizerOverrides?.MESSAGE_LAZY_IMAGES));
                formattedMessageHtmlCache.set(message, { sig, html: messageHtml });
            }
            results.set(messageId, { messageHtml });
        });
    }
    // Keep body hooks ahead of reasoning hooks, but do not parse every long thought in one DOM commit.
    await prepareEach(detailIds, messageId => {
        const message = messages[messageId];
        const entry = results.get(messageId);
        if (!message || !entry) return;
        const prepared = prepareReasoningDisplay(message, messageId);
        if (prepared) entry.preparedReasoning = prepared;
    });
    // A late hook registered while this batch awaited the regex worker or a frame yield must
    // not be skipped for messages that are about to mount with pre-hook output.
    if (isCurrent() && MessageFormatter.epoch !== startEpoch) {
        const isLive = (/** @type {number} */ messageId) => messages[messageId] !== undefined;
        return prepareMessageContent({
            messages,
            messageIds: messageIds.filter(isLive),
            detailIds: detailIds.filter(isLive),
            isCurrent,
        });
    }
    return results;
}
