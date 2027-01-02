// @ts-check

import { SVGInject } from '../../lib.js';
import { getScriptRuntime } from './script-runtime.js';
import {
    createModelIcon,
    formatMessageTimestampCached,
    formattedMessageHtmlCache,
    getMessageTextHTML,
    messageFormatting,
} from './message-formatting.js';
import { formatGenerationTimer, updateMessageGenerationInfo } from '../message-generation-info.js';
import {
    replaceMesTextHtmlWithRuntimePolicy,
    replaceTransientMesTextHtmlWithRuntimePolicy,
} from '../tauri/message/mes-text-write.js';
import { LegacyMcpOutcomeUnknownError } from '../tauritavern/legacy-mcp-tools.js';
import { power_user } from '../power-user.js';
import { updateBookmarkDisplay } from '../bookmarks.js';
import { delay, humanFileSize } from '../utils.js';
import { debounce_timeout, MEDIA_DISPLAY, MEDIA_TYPE, SCROLL_BEHAVIOR } from '../constants.js';
import { applyCharacterTagsToMessageDivs } from '../tags.js';
import { user_avatar } from '../personas.js';
import { cloneTemplateElement } from '../templates.js';
import { ToolManager } from '../tool-calling.js';
import { updateReasoningUI } from '../reasoning.js';
import { hasItemizedPromptForMessage } from '../itemized-prompts.js';
import { setAriaRelation } from '../dom-handlers.js';
import { AudioPlayer } from '../audio-player.js';
import { isAtChatEnd } from '../../tauri/main/adapters/chat-surface/chat-dom-adapter.js';

/**
 * @typedef {object} MediaState
 * @property {number} currentTime
 * @property {boolean} paused
 */

/** @type {Map<string, SVGElement>} */
const modelIconSvgCache = new Map();
/** @type {Map<string, Promise<SVGElement | null>>} */
const modelIconSvgPending = new Map();

/**
 * Toggles element display without triggering jQuery's `getComputedStyle` layout flush.
 * @param {Element | null | undefined} element
 * @param {boolean} visible
 */
export function setElementDisplayVisible(element, visible) {
    if (!(element instanceof HTMLElement)) {
        return;
    }
    const nextDisplay = visible ? '' : 'none';
    if (element.style.display !== nextDisplay) {
        element.style.display = nextDisplay;
    }
}

/**
 * Loads and injects a model SVG icon once per API name so virtualized message
 * remounts clone the cached `<svg>` synchronously without repeating `Image` loads
 * or `SVGInject` passes.
 * @param {string} apiName
 * @returns {Promise<SVGElement | null>}
 */
function loadModelIconSvg(apiName) {
    const cached = modelIconSvgCache.get(apiName);
    if (cached) {
        return Promise.resolve(cached);
    }
    const pending = modelIconSvgPending.get(apiName);
    if (pending) {
        return pending;
    }
    /** @type {Promise<SVGElement | null>} */
    const promise = new Promise((resolve) => {
        const image = createModelIcon(apiName);
        image.onload = async function () {
            try {
                const host = document.createElement('div');
                host.appendChild(image);
                await SVGInject(image);
                const injected = host.firstElementChild;
                if (injected instanceof SVGElement) {
                    injected.removeAttribute('title');
                    modelIconSvgCache.set(apiName, injected);
                    resolve(injected);
                    return;
                }
            } catch (error) {
                console.warn(`Failed to inject model icon for ${apiName}:`, error);
            }
            resolve(null);
        };
        image.onerror = () => resolve(null);
    }).finally(() => {
        modelIconSvgPending.delete(apiName);
    });
    modelIconSvgPending.set(apiName, promise);
    return promise;
}

/**
 * Inserts or replaces an SVG icon adjacent to the provided message's timestamp.
 *
 * @param {any} mes - The message element containing the timestamp where the icon should be inserted or replaced.
 * @param {Record<string, any> | undefined} extra - Contains the API and model details.
 */
function insertSVGIcon(mes, extra) {
    const apiName = extra?.api || '';
    const root = mes?.[0];

    if (!apiName || !(root instanceof HTMLElement)) {
        return;
    }

    const tooltip = extra?.model ? `${apiName} - ${extra.model}` : apiName;
    /** @param {Element} target @param {string} className @param {boolean} insertBefore @param {SVGElement} template */
    const placeSvg = (target, className, insertBefore, template) => {
        const svg = /** @type {SVGElement} */ (template.cloneNode(true));
        svg.classList.add(className);
        svg.setAttribute('title', tooltip);
        const existing = insertBefore ? target.previousElementSibling : target.nextElementSibling;
        if (existing?.classList.contains(className)) {
            existing.replaceWith(svg);
        } else if (insertBefore) {
            target.before(svg);
        } else {
            target.after(svg);
        }
    };

    /** @param {string} className @param {string} targetSelector @param {boolean} insertBefore */
    const insertIcon = (className, targetSelector, insertBefore) => {
        const target = root.querySelector(targetSelector);
        if (!target) {
            return;
        }
        const cached = modelIconSvgCache.get(apiName);
        if (cached) {
            placeSvg(target, className, insertBefore, cached);
            return;
        }
        void loadModelIconSvg(apiName).then((template) => {
            if (template) {
                placeSvg(target, className, insertBefore, template);
            }
        });
    };

    insertIcon('timestamp-icon', '.timestamp', false);
    insertIcon('thinking-icon', '.mes_reasoning_header_title', true);
}

/**
 * Re-renders a message block with updated content.
 * @param {number} messageId Message ID
 * @param {Record<string, any>} message Message object
 * @param {object} [options={}] Optional arguments
 * @param {boolean} [options.rerenderMessage=true] Whether to re-render the message content (inside `<c>.mes_text</c>`)
 */
export function updateMessageBlock(messageId, message, { rerenderMessage = true } = {}) {
    if (message && typeof message === 'object') {
        formattedMessageHtmlCache.delete(message);
    }
    const { chatElement } = getScriptRuntime();
    const messageElement = chatElement.find(`[mesid="${messageId}"]`);
    if (messageElement.length === 0) {
        return;
    }
    if (rerenderMessage) {
        replaceMesTextHtmlWithRuntimePolicy(
            /** @type {HTMLElement} */ (messageElement[0]),
            getMessageTextHTML(message, { messageId }),
        );
    }

    const { tokenRate } = formatGenerationTimer(message.gen_started, message.gen_finished, message.extra?.token_count);
    updateMessageGenerationInfo(messageElement[0], message, tokenRate);
    updateReasoningUI(messageElement);

    appendMediaToMessage(message, messageElement);
}

// Accessors are installed on every message, including history outside the DOM.
// They read the receiver's current array without capturing a message or its attachments.
/**
 * @param {string} name
 * @param {string} collection
 * @param {(item: any) => boolean} [filter]
 * @param {(item: any) => any} [select]
 * @returns {PropertyDescriptor}
 */
function legacyMediaAlias(name, collection, filter = () => true, select = item => item) {
    return {
        /** @this {Record<string, any>} */
        get() {
            console.trace(`Attempting to GET an array-wrapped property '${name}'. Use the array property '${collection}' instead.`);
            const values = this[collection];
            return Array.isArray(values) ? values.filter(filter).map(select)[0] : undefined;
        },
        set() {
            console.trace(`Attempting to SET an array-wrapped property '${name}'. Use the array property '${collection}' instead.`);
        },
        enumerable: false,
        configurable: false,
    };
}

const legacyMediaAliases = Object.entries({
    file: legacyMediaAlias('file', 'files'),
    image: legacyMediaAlias('image', 'media', item => item.type === MEDIA_TYPE.IMAGE, item => item.url),
    video: legacyMediaAlias('video', 'media', item => item.type === MEDIA_TYPE.VIDEO, item => item.url),
});

/**
 * Ensures that the message media properties are arrays, adding getters/setters for single media items.
 * @param {Record<string, any>} mes Message object
 */
export function ensureMessageMediaIsArray(mes) {
    /**
     * @param {Record<string, any>} obj
     * @param {string} name
     */
    function isPlainObjectProperty(obj, name) {
        const descriptor = Object.getOwnPropertyDescriptor(obj, name);
        return descriptor?.enumerable && descriptor.configurable && descriptor.writable;
    }

    /**
     * Migrates image swipes from a single image property to an array.
     * @param {Record<string, any>} obj
     */
    function migrateMediaToArray(obj) {
        if (isPlainObjectProperty(obj, 'file')) {
            if (!Array.isArray(obj.files)) {
                obj.files = [];
            }
            const fileValue = obj.file;
            delete obj.file;
            if (fileValue) {
                obj.files.push(fileValue);
            }
        }

        if (Array.isArray(obj.image_swipes)) {
            if (!Array.isArray(obj.media)) {
                obj.media = [];
            }
            for (const swipe of obj.image_swipes) {
                if (swipe && typeof swipe === 'string') {
                    obj.media_display = MEDIA_DISPLAY.GALLERY;
                    obj.media.push({ type: MEDIA_TYPE.IMAGE, url: swipe });
                }
            }
            delete obj.image_swipes;
        }

        if (isPlainObjectProperty(obj, 'image')) {
            if (!Array.isArray(obj.media)) {
                obj.media = [];
            }
            const imageValue = obj.image;
            delete obj.image;
            if (imageValue && typeof imageValue === 'string') {
                obj.media.push({ type: MEDIA_TYPE.IMAGE, url: imageValue });
            }
            if (obj.media_display === MEDIA_DISPLAY.GALLERY) {
                const selectedIndex = obj.media.findIndex((/** @type {any} */ t) => t.url === imageValue);
                if (selectedIndex > -1) {
                    obj.media_index = selectedIndex;
                }
            }
            obj.media = obj.media.filter((/** @type {any} */ v, /** @type {number} */ i, /** @type {any[]} */ a) => i === a.findIndex((/** @type {any} */ t) => t.url === v.url));
        }

        if (isPlainObjectProperty(obj, 'video')) {
            if (!Array.isArray(obj.media)) {
                obj.media = [];
            }
            const videoValue = obj.video;
            delete obj.video;
            if (videoValue && typeof videoValue === 'string') {
                obj.media.push({ type: MEDIA_TYPE.VIDEO, url: videoValue });
            }
        }
    }

    if (!mes || !mes.extra || typeof mes.extra !== 'object') {
        return;
    }

    migrateMediaToArray(mes.extra);
    for (const [name, descriptor] of legacyMediaAliases) {
        if (!Object.getOwnPropertyDescriptor(mes.extra, name)?.get) {
            Object.defineProperty(mes.extra, name, descriptor);
        }
    }
}

/**
 * Gets the media display setting for a message.
 * @param {Record<string, any>} mes Message object
 * @returns {string} Media display setting
 */
export function getMediaDisplay(mes) {
    const value = mes?.extra?.media_display || power_user.media_display || MEDIA_DISPLAY.LIST;
    return Object.values(MEDIA_DISPLAY).includes(value) ? value : MEDIA_DISPLAY.LIST;
}

/**
 * Gets the media index for a message.
 * @param {Record<string, any>} mes Message object
 * @returns {number} Media index
 */
export function getMediaIndex(mes) {
    if (!Array.isArray(mes?.extra?.media)) {
        return 0;
    }
    const value = mes.extra?.media_index;
    if (isNaN(/** @type {any} */ (value)) || value < 0 || value >= mes.extra.media.length) {
        return 0;
    }
    return value;
}

/**
 * Appends image or file to the message element.
 * @param {Record<string, any>} mes Message object
 * @param {any} messageElement Message element
 * @param {string} [scrollBehavior] Scroll behavior when adjusting scroll position
 */
export function appendMediaToMessage(mes, messageElement, scrollBehavior = SCROLL_BEHAVIOR.ADJUST) {
    const rt = getScriptRuntime();
    ensureMessageMediaIsArray(mes);

    const fileWrapper = messageElement.find('.mes_file_wrapper');
    const mediaWrapper = messageElement.find('.mes_media_wrapper');

    const hasMedia = Array.isArray(mes?.extra?.media) && mes.extra.media.length > 0;
    const hasFiles = Array.isArray(mes?.extra?.files) && mes.extra.files.length > 0;
    const mediaDisplay = hasMedia ? getMediaDisplay(mes) : null;
    const hideMessageText = hasMedia && mes?.extra?.inline_image === false;

    // On a message already in the page, the new image must be loaded before it replaces the old one.
    const lazyImages = !messageElement[0]?.isConnected && !isAtChatEnd(Number(messageElement.attr('mesid')), rt.chat.length - 1);

    /** @type {any[]} */
    const mediaBlocks = [];
    /** @type {Promise<void>[]} */
    const mediaPromises = [];

    const shouldScroll = (hasMedia || hasFiles) && scrollBehavior !== SCROLL_BEHAVIOR.NONE;
    const chatHeight = shouldScroll && scrollBehavior !== SCROLL_BEHAVIOR.KEEP ? rt.getChatScrollHeight() : 0;
    const scrollPosition = shouldScroll ? rt.getChatScrollTop() : 0;
    const doAdjustScroll = () => {
        if (!shouldScroll || !rt.chatElement[0].contains(messageElement[0])) return;
        if (scrollBehavior === SCROLL_BEHAVIOR.KEEP) {
            rt.setChatScrollTop(scrollPosition);
            return;
        }
        const newChatHeight = rt.getChatScrollHeight();
        const diff = newChatHeight - chatHeight;
        rt.setChatScrollTop(scrollPosition + diff);
    };

    // Set media display attribute
    messageElement.attr('data-media-display', mediaDisplay);
    // Toggle text visibility
    messageElement.find('.mes_text').toggleClass('inline_media', hideMessageText);

    /**
     * Appends a single image attachment to the message element.
     * @param {Record<string, any>} attachment Image attachment object
     * @param {number} index Index of the image attachment
     * @returns {any} The appended image container element
     */
    function appendImageAttachment(attachment, index) {
        const template = cloneTemplateElement('#message_image_template', '.mes_img_container');
        template.attr('data-index', index);

        const image = template.find('.mes_img');
        if (lazyImages) {
            image.attr('loading', 'lazy');
        }
        image.attr('src', attachment.url);
        image.attr('title', attachment.title || mes.extra.title || '');
        /** @type {Promise<void>} */
        const settled = new Promise((resolve) => {
            function onLoad() {
                image.removeAttr('alt');
                image.removeClass('error');
                resolve();
            }
            function onError() {
                image.attr('alt', '');
                image.addClass('error');
                resolve();
            }
            if (image.prop('complete')) {
                onLoad();
            } else {
                image.off('load').on('load', onLoad);
                image.off('error').on('error', onError);
            }
        });
        if (!lazyImages) {
            mediaPromises.push(settled);
        }

        mediaBlocks.push(template);
        return template;
    }

    /**
     * Appends a single video attachment to the message element.
     * @param {Record<string, any>} attachment Video attachment object
     * @param {number} index Index of the video attachment
     * @returns {any} The appended video container element
     */
    function appendVideoAttachment(attachment, index) {
        const template = cloneTemplateElement('#message_video_template', '.mes_video_container');
        template.attr('data-index', index);

        const video = template.find('.mes_video');
        video.attr('src', attachment.url);
        video.attr('title', attachment.title || mes.extra.title || '');
        mediaPromises.push(new Promise((resolve) => {
            function onLoad() {
                resolve();
            }
            function onError() {
                video.addClass('error');
                resolve();
            }
            if (video.prop('readyState') >= HTMLMediaElement.HAVE_CURRENT_DATA) {
                onLoad();
            } else {
                video.off('loadeddata').on('loadeddata', onLoad);
                video.off('error').on('error', onError);
            }
        }));

        mediaBlocks.push(template);
        return template;
    }

    /**
     * Appends a single audio attachment to the message element.
     * @param {Record<string, any>} attachment Audio attachment object
     * @param {number} index Index of the audio attachment
     * @returns {any} The appended audio container element
     */
    function appendAudioAttachment(attachment, index) {
        const template = cloneTemplateElement('#message_audio_template', '.mes_audio_container');
        template.attr('data-index', index);
        const audio = template.find('.mes_audio');
        audio.attr('src', attachment.url);
        audio.attr('title', attachment.title || mes.extra.title || '');

        mediaPromises.push(new Promise((resolve) => {
            function onLoad() {
                resolve();
            }
            function onError() {
                audio.addClass('error');
                resolve();
            }
            if (audio.prop('readyState') >= HTMLMediaElement.HAVE_CURRENT_DATA) {
                onLoad();
            } else {
                audio.off('loadeddata').on('loadeddata', onLoad);
                audio.off('error').on('error', onError);
            }
        }));

        new AudioPlayer(/** @type {HTMLElement} */ (audio.get(0)), /** @type {HTMLElement} */ (template.get(0)));

        mediaBlocks.push(template);
        return template;
    }

    /**
     * Appends a media attachment to the message element.
     * @param {Record<string, any>} attachment Media attachment object
     * @param {number} index Index of the media attachment
     * @returns {any} The appended media container element
     */
    function appendMediaAttachment(attachment, index) {
        if (!attachment.type) {
            attachment.type = MEDIA_TYPE.IMAGE;
        }
        switch (attachment.type) {
            case MEDIA_TYPE.IMAGE:
                return appendImageAttachment(attachment, index);
            case MEDIA_TYPE.VIDEO:
                return appendVideoAttachment(attachment, index);
            case MEDIA_TYPE.AUDIO:
                return appendAudioAttachment(attachment, index);
        }

        console.warn(`Unknown media type: ${attachment.type}, defaulting to image.`, attachment);
        return appendImageAttachment(attachment, index);
    }

    /**
     * Saves the current playback times of media elements in the message.
     * @returns {Map<string, MediaState>} Media playback times by source URL
     */
    function saveMediaStates() {
        /** @type {Map<string, MediaState>} */
        const states = new Map();
        const media = mediaWrapper.find('video, audio');
        media.each((/** @type {number} */ _, /** @type {unknown} */ element) => {
            if (element instanceof HTMLMediaElement) {
                if (!element.currentSrc || element.readyState === HTMLMediaElement.HAVE_NOTHING) {
                    return;
                }
                const state = { currentTime: element.currentTime, paused: element.paused };
                states.set(element.currentSrc, state);
            }
        });
        return states;
    }

    /**
     * Restores the playback times of media elements in the message.
     * @param {Map<string, MediaState>} states Media playback times by source URL
     */
    function restoreMediaStates(states) {
        const media = mediaWrapper.find('video, audio');
        media.each((/** @type {number} */ _, /** @type {unknown} */ element) => {
            if (element instanceof HTMLMediaElement) {
                const restoreState = () => {
                    const state = states.get(element.currentSrc);
                    if (!state) {
                        return;
                    }
                    element.currentTime = state.currentTime;
                    if (!state.paused) {
                        element.play();
                    }
                };
                if (element.readyState < HTMLMediaElement.HAVE_METADATA) {
                    element.addEventListener('loadedmetadata', () => restoreState(), { once: true });
                } else {
                    restoreState();
                }
            }
        });
    }

    // Add media gallery to message
    if (hasMedia && mediaDisplay === MEDIA_DISPLAY.GALLERY) {
        const mediaIndex = getMediaIndex(mes);
        const selectedMedia = mes.extra.media[mediaIndex];

        const galleryControls = cloneTemplateElement('#message_gallery_controls', '.mes_img_swipes');
        const counter = galleryControls.find('.mes_img_swipe_counter');
        counter.text(`${mediaIndex + 1}/${mes.extra.media.length}`);

        const template = appendMediaAttachment(selectedMedia, mediaIndex);
        template.addClass('img_swipes');
        template.append(galleryControls);
    }

    // Add media as a list to message
    if (hasMedia && mediaDisplay === MEDIA_DISPLAY.LIST) {
        for (let index = 0; index < mes.extra.media.length; index++) {
            const attachment = mes.extra.media[index];
            appendMediaAttachment(attachment, index);
        }
    }

    // Remove existing file containers
    fileWrapper.empty();

    // Add files to message
    if (hasFiles) {
        for (let index = 0; index < mes.extra.files.length; index++) {
            const file = mes.extra.files[index];
            const template = cloneTemplateElement('#message_file_template', '.mes_file_container');
            template.attr('data-index', index);
            template.find('.mes_file_name').text(file.name).attr('title', file.name);
            template.find('.mes_file_size').text(humanFileSize(file.size)).attr('title', file.size);
            fileWrapper.append(template);
        }
    }

    // Early return if no media
    if (!hasMedia) {
        mediaWrapper.empty();
        doAdjustScroll();
        return;
    }

    // TODO: Consider making this awaitable
    Promise.race([Promise.all(mediaPromises), delay(debounce_timeout.short)]).then(() => {
        const states = saveMediaStates();
        mediaWrapper.empty().append(mediaBlocks);
        restoreMediaStates(states);
        doAdjustScroll();
    });
}

/**
 * Shows or hides the Prompt display button
 * @param {Record<string, any>} message Message object
 * @param {object} [options] Options
 * @param {number} [options.messageId] Message ID
 * @param {any} [options.messageElement] Message element
 * @return {void}
 */
function updateMessageItemizedPromptButton(message, { messageId, messageElement } = {}) {
    const rt = getScriptRuntime();
    const resolvedMessageId = messageId ?? rt.chat.indexOf(message);
    const resolvedElement = messageElement ?? rt.chatElement.find(`.mes[mesid="${resolvedMessageId}"]`);
    if (!message.is_user && hasItemizedPromptForMessage(resolvedMessageId)) {
        const promptButton = resolvedElement[0]?.querySelector('.mes_prompt');
        if (promptButton instanceof HTMLElement) {
            promptButton.style.display = '';
        }
    }
}

/** @type {WeakMap<object, any[]>} */
const pendingToolInvocations = new WeakMap();

/** @param {Record<string, any>} ownerMessage */
function refreshToolCallUI(ownerMessage) {
    const rt = getScriptRuntime();
    const $ = /** @type {any} */ (globalThis).$;
    const ownerId = rt.chat.indexOf(ownerMessage);
    const element = ownerId >= 0 ? rt.chatSurface.getMessageElement(ownerId) : null;
    if (element instanceof HTMLElement) {
        try {
            updateToolCallUI($(element), ownerId);
        } catch (error) {
            console.error('Failed to refresh pending tool calls:', error);
        }
    }
}

/**
 * @param {Record<string, any>} ownerMessage
 * @param {Array<Record<string, any>>} calls
 */
export function showPendingToolCalls(ownerMessage, calls) {
    pendingToolInvocations.set(ownerMessage, calls.map(call => ({ ...call })));
    refreshToolCallUI(ownerMessage);
}

/**
 * @param {Record<string, any>} ownerMessage
 * @param {Record<string, any>} invocation
 */
export function completePendingToolCall(ownerMessage, invocation) {
    const call = pendingToolInvocations.get(ownerMessage)?.find(item => item.id === invocation.id);
    if (!call) {
        console.error(`Pending tool call "${invocation.id}" is missing`);
        return;
    }
    Object.assign(call, { result: invocation.result, error: invocation.error === true });
    refreshToolCallUI(ownerMessage);
}

/** @param {Record<string, any>} ownerMessage */
export function clearPendingToolCalls(ownerMessage) {
    if (pendingToolInvocations.delete(ownerMessage)) {
        refreshToolCallUI(ownerMessage);
    }
}

/**
 * @param {Record<string, any>} ownerMessage
 * @param {unknown} error
 */
export function handleToolInvocationError(ownerMessage, error) {
    clearPendingToolCalls(ownerMessage);
    if (error instanceof LegacyMcpOutcomeUnknownError) {
        const toastr = /** @type {any} */ (globalThis).toastr;
        toastr.warning(
            `One or more tools in this batch may have executed, but an MCP result is unknown. TauriTavern did not retry or save a partial tool turn. Check the MCP server and affected systems before trying again.\n\n${error.message}`,
            'MCP tool result unknown',
            { timeOut: 0, extendedTimeOut: 0, closeButton: true },
        );
    }
}

/**
 * @param {any} messageElement
 * @param {number} messageId
 */
function updateToolCallUI(messageElement, messageId) {
    const { chat } = getScriptRuntime();
    const host = /** @type {(HTMLElement & { __ttToolProjectionHtml?: string }) | undefined} */ (messageElement.find('.mes_tool_calls')[0]);
    if (!(host instanceof HTMLElement)) {
        throw new Error(`Message ${messageId} is missing its tool-call projection host`);
    }

    const invocations = pendingToolInvocations.get(chat[messageId]) ?? [];
    const html = invocations.length > 0 ? ToolManager.formatToolInvocationMessage(invocations) : '';
    if (host.__ttToolProjectionHtml !== html) {
        host.innerHTML = html;
        host.__ttToolProjectionHtml = html;
    }
    host.hidden = invocations.length === 0;
    host.setAttribute('aria-busy', invocations.length > 0 ? 'true' : 'false');
}

/**
 * Adds a single message to the chat.
 * @param {Record<string, any>} mes Message object
 * @param {object} [options] Options
 * @param {string} [options.type] Deprecated. Use updateMessageElement instead.
 * @param {number | null} [options.insertAfter=null] Message ID to insert the new message after
 * @param {boolean} [options.scroll=true] Whether to scroll to the new message
 * @param {number | null} [options.insertBefore=null] Message ID to insert the new message before
 * @param {number | null} [options.forceId=null] Force the message ID
 * @param {boolean} [options.showSwipes=true] Whether to refresh the swipe buttons.
 * @param {boolean} [options.transient=false] Whether content is still being generated.
 * @returns {any} The newly added message element
 */
export function addOneMessage(mes, { type = undefined, insertAfter = null, scroll = true, insertBefore = null, forceId = null, showSwipes = true, transient = false } = {}) {
    const rt = getScriptRuntime();
    const $ = /** @type {any} */ (globalThis).$;
    // Callers push the new message to chat before calling addOneMessage
    const messageId = (() => {
        if (typeof forceId === 'number') {
            return forceId;
        }
        if (typeof insertBefore === 'number') {
            return insertBefore - 1;
        }
        if (typeof insertAfter === 'number') {
            return insertAfter + 1;
        }
        const index = rt.chat.indexOf(mes);
        if (index !== -1) {
            return index;
        }
        return rt.chat.length - 1;
    })();

    let messageElement;

    if (type === 'swipe') {
        // Forbidden black magic
        // This allows to use "continue" on user messages
        mes.swipe_id ??= 0;
        mes.swipes ??= [mes.mes];
        //This keeps listeners intact.
        messageElement = rt.chatElement.find(`[mesid="${messageId}"]`);
        updateMessageElement(mes, { messageId, messageElement, adjustMediaScroll: scroll ? SCROLL_BEHAVIOR.ADJUST : SCROLL_BEHAVIOR.NONE, transient });
    } else {
        rt.reconcileMountedChatSurface({
            includeMessageIds: [messageId],
            materializeOptionsByMessageId: new Map([[
                messageId,
                { adjustMediaScroll: scroll ? SCROLL_BEHAVIOR.ADJUST : SCROLL_BEHAVIOR.NONE, transient },
            ]]),
        });
        messageElement = $(rt.chatSurface.getMessageElement(messageId));
    }

    if (showSwipes) rt.refreshActiveSwipeButtons([messageId]);
    // Don't scroll if not inserting last
    if (!insertAfter && !insertBefore && scroll) {
        scrollChatToBottom({ waitForFrame: true });
    }

    applyCharacterTagsToMessageDivs({ mesIds: /** @type {any} */ (messageId) });
    rt.updateEditArrowClasses();
    return messageElement;
}

/**
 * Creates the element of a single message as if it were the last message or at forceMesId
 * @param {Record<string, any>} mes Message object
 * @param {object} [options] Options
 * @param {number} [options.messageId] Force the message ID
 * @param {any} [options.messageElement] This message element will be updated with the ChatMessage object.
 * @param {string} [options.adjustMediaScroll] Scroll behavior option passed to appendMediaToMessage.
 * @param {string} [options.messageHtml] Fully formatted message body.
 * @param {any} [options.preparedReasoning]
 * @param {boolean} [options.transient=false] Whether to defer content processors and runtimes.
 * @returns {any} Rendered HTMLElement.
 */
export function updateMessageElement(mes, { messageId, messageElement, adjustMediaScroll = SCROLL_BEHAVIOR.NONE, messageHtml, preparedReasoning, transient = false } = {}) {
    const rt = getScriptRuntime();
    const $ = /** @type {any} */ (globalThis).$;
    const resolvedMessageId = messageId ?? (rt.chat.length - 1);
    const isFreshTemplate = messageElement === undefined;
    if (isFreshTemplate) {
        const templateRoot = rt.messageTemplate[0];
        messageElement = templateRoot ? $(/** @type {HTMLElement} */ (templateRoot.cloneNode(true))) : rt.messageTemplate.clone();
    }
    let avatarImg = rt.getThumbnailUrl('persona', user_avatar);

    //for non-user messages
    if (!mes.is_user) {
        if (mes.force_avatar) {
            avatarImg = mes.force_avatar;
        } else if (rt.this_chid === undefined) {
            avatarImg = rt.system_avatar;
        } else if (rt.characters[rt.this_chid] && rt.characters[rt.this_chid].avatar !== 'none') {
            avatarImg = rt.getThumbnailUrl('avatar', rt.characters[rt.this_chid].avatar);
        } else {
            avatarImg = rt.default_avatar;
        }
        //old processing:
        //if message is from system, use the name provided in the message JSONL to proceed,
        //if not system message, use name2 (char's name) to proceed
        //characterName = mes.is_system || mes.force_avatar ? mes.name : name2;
    } else if (mes.is_user && mes.force_avatar) {
        // Special case for persona images.
        avatarImg = mes.force_avatar;
    }
    const timestamp = formatMessageTimestampCached(mes.send_date);
    const messageHTML = messageHtml ?? getMessageTextHTML(mes, { messageId: resolvedMessageId });
    const bookmarkLink = mes?.extra?.bookmark_link;
    const tokenCount = mes.extra?.token_count;
    const { timerValue, timerTitle, tokenRate } = formatGenerationTimer(mes.gen_started, mes.gen_finished, mes.extra?.token_count, mes.extra?.reasoning_duration, mes.extra?.time_to_first_token);

    const root = /** @type {HTMLElement} */ (messageElement[0]);
    root.setAttribute('mesid', String(resolvedMessageId));
    root.setAttribute('swipeid', String(mes.swipe_id ?? 0));
    root.setAttribute('ch_name', String(mes.name ?? ''));
    root.setAttribute('is_user', String(Boolean(mes.is_user)));
    root.setAttribute('is_system', String(!!mes.is_system));
    if (bookmarkLink !== undefined && bookmarkLink !== null) {
        root.setAttribute('bookmark_link', String(bookmarkLink));
    } else if (!isFreshTemplate) {
        root.removeAttribute('bookmark_link');
    }
    root.setAttribute('force_avatar', String(!!mes.force_avatar));
    root.setAttribute('timestamp', timestamp);
    root.setAttribute('type', String(mes.extra?.type ?? ''));

    const avatarEl = root.querySelector('.avatar img');
    if (avatarEl instanceof HTMLImageElement) {
        avatarEl.setAttribute('src', avatarImg);
        avatarEl.addEventListener('error', function () {
            this.style.display = 'none';
            if (this.parentElement) {
                this.parentElement.innerHTML = '<div class="missing-avatar fa-solid fa-user-slash"></div>';
            }
        }, { once: true });
    }
    const author = root.querySelector('.name_text');
    if (author) author.textContent = mes.name ?? '';
    const timestampEl = root.querySelector('.timestamp');
    if (timestampEl) {
        timestampEl.textContent = timestamp;
        timestampEl.setAttribute('title', `${mes.extra?.api ? mes.extra.api + ' - ' : ''}${mes.extra?.model ?? ''}`);
    }
    const number = root.querySelector('.mesIDDisplay');
    if (number) number.textContent = `#${resolvedMessageId}`;
    setAriaRelation(root, 'labelledby', /** @type {Element} */ (author), /** @type {Element} */ (number));
    const actions = root.querySelector('.extraMesButtons');
    setAriaRelation(/** @type {Element} */ (root.querySelector('.extraMesButtonsHint')), 'controls', /** @type {Element} */ (actions));
    setAriaRelation(/** @type {Element} */ (root.querySelector('.del_checkbox')), 'describedby', /** @type {Element} */ (author), /** @type {Element} */ (number));
    if (tokenCount) {
        const tokenEl = root.querySelector('.tokenCounterDisplay');
        if (tokenEl) tokenEl.textContent = `${tokenCount}t`;
    }
    if (mes.title) root.setAttribute('title', mes.title);
    if (timerValue) {
        const timerEl = root.querySelector('.mes_timer');
        if (timerEl) {
            timerEl.setAttribute('title', timerTitle ?? '');
            timerEl.textContent = timerValue;
        }
    }
    updateMessageGenerationInfo(root, mes, tokenRate);
    bookmarkLink && updateBookmarkDisplay(messageElement);

    if (mes.extra?.bias) {
        const bias = messageFormatting(mes.extra.bias, '', false, false, -1, {}, false);
        const biasEl = root.querySelector('.mes_bias');
        if (biasEl) biasEl.innerHTML = bias;
    }

    const hasReasoningState = Boolean(
        preparedReasoning
        || mes.extra?.reasoning
        || mes.extra?.reasoning_duration
        || mes.extra?.reasoning_display_text,
    );
    if (!isFreshTemplate || hasReasoningState) {
        updateReasoningUI(messageElement, preparedReasoning !== undefined ? { preparedReasoning } : {});
    }
    if (!isFreshTemplate || pendingToolInvocations.has(rt.chat[resolvedMessageId])) {
        updateToolCallUI(messageElement, resolvedMessageId);
    }

    if (power_user.timestamp_model_icon && mes.extra?.api) {
        insertSVGIcon(messageElement, mes.extra);
    }

    const isSmallSys = mes?.extra?.isSmallSys === true || mes.role === 'tool';
    const isToolCall = mes.role === 'tool' || Array.isArray(mes?.extra?.tool_invocations);
    if (isSmallSys || !isFreshTemplate) root.classList.toggle('smallSysMes', isSmallSys);
    if (isToolCall || !isFreshTemplate) root.classList.toggle('toolCall', isToolCall);
    if (mes.role === 'tool') {
        root.setAttribute('data-message-role', 'tool');
    } else if (!isFreshTemplate) {
        root.removeAttribute('data-message-role');
    }

    updateMessageItemizedPromptButton(mes, { messageId: resolvedMessageId, messageElement });

    const extra = mes.extra;
    const hasExtraMediaOrFiles = Boolean(
        extra && (
            (Array.isArray(extra.media) && extra.media.length > 0)
            || (Array.isArray(extra.files) && extra.files.length > 0)
            || (Array.isArray(extra.image_swipes) && extra.image_swipes.length > 0)
            || Object.getOwnPropertyDescriptor(extra, 'image')?.enumerable
            || Object.getOwnPropertyDescriptor(extra, 'video')?.enumerable
            || Object.getOwnPropertyDescriptor(extra, 'file')?.enumerable
        ),
    );
    if (!isFreshTemplate || hasExtraMediaOrFiles || adjustMediaScroll !== SCROLL_BEHAVIOR.NONE) {
        appendMediaToMessage(mes, messageElement, adjustMediaScroll);
    }
    const replaceContent = transient ? replaceTransientMesTextHtmlWithRuntimePolicy : replaceMesTextHtmlWithRuntimePolicy;
    replaceContent(
        root,
        messageHTML,
    );
    // Set the swipes counter for all non-user messages.
    if (!mes.is_user && mes.role !== 'tool') {
        rt.updateSwipeCounter(resolvedMessageId, { message: mes, messageElement });
    }

    return messageElement;
}

/**
 * Returns the URL of the avatar for the given character Id.
 * @param {number | string} characterId Character Id
 * @returns {string} Avatar URL
 */
export function getCharacterAvatar(characterId) {
    const rt = getScriptRuntime();
    const character = rt.characters[characterId];
    const avatarImg = character?.avatar;

    if (!avatarImg || avatarImg === 'none') {
        return rt.default_avatar;
    }

    return formatCharacterAvatar(avatarImg);
}

/**
 * @param {string} characterAvatar
 * @returns {string}
 */
export function formatCharacterAvatar(characterAvatar) {
    return `characters/${characterAvatar}`;
}

export function shouldCountMessageTokens() {
    return power_user.message_token_count_enabled || power_user.message_token_rate_enabled;
}

/** @type {number | null} */
let chatBottomFrame = null;

export function cancelChatBottomFrame() {
    // Animation frame IDs can wrap to zero.
    if (chatBottomFrame !== null) cancelAnimationFrame(chatBottomFrame);
    chatBottomFrame = null;
}

/**
 * Scrolls the chat to the bottom if configured to do so.
 * @param {object} [options] Options
 * @param {boolean} [options.waitForFrame] If true, waits for the animation frame before scrolling
 * @param {boolean} [options.respectScrollLock] If true, skips scrolling when the user locked or is actively interacting with chat scroll
 */
export function scrollChatToBottom({ waitForFrame, respectScrollLock = false } = {}) {
    if (!power_user.auto_scroll_chat_to_bottom) {
        return;
    }

    const doScroll = () => {
        chatBottomFrame = null;
        const rt = getScriptRuntime();
        if (respectScrollLock && (rt.scrollLock || rt.isChatScrollUserInteracting)) {
            return;
        }
        let position = rt.getChatScrollHeight();

        if (power_user.waifuMode) {
            const lastMessage = rt.chatElement.find('.mes.last_mes');
            if (lastMessage.length) {
                const lastMessagePosition = lastMessage.position().top;
                position = rt.getChatScrollTop() + lastMessagePosition;
            }
        }

        // A theme's smooth scrolling would animate through intermediate positions
        // and make automatic layout corrections look like user gestures.
        rt.chatSurface.scroll.scrollTo({ top: position, behavior: 'instant' });
    };

    cancelChatBottomFrame();

    if (respectScrollLock) {
        const rt = getScriptRuntime();
        if (rt.scrollLock || rt.isChatScrollUserInteracting) {
            return;
        }
    }

    if (!waitForFrame) {
        doScroll();
        return;
    }

    // This prevents layout thrashing.
    // https://developer.mozilla.org/en-US/docs/Web/API/Window/requestAnimationFrame#return_value
    // https://gist.github.com/paulirish/5d52fb081b3570c81e3a#file-what-forces-layout-md
    chatBottomFrame = requestAnimationFrame(doScroll);
}
