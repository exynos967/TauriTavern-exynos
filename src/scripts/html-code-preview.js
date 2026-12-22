import { getChatSurfaceParticipantRegistry } from '../tauri/main/services/chat-surface/runtime.js';
import { mountTavernHelperSandbox } from '../tauri/main/services/tavern-helper/sandbox-host-controller.js';
import {
    hashFloorScripts, isFloorScriptTrusted, revokeFloorScript, subscribeFloorScriptTrust, trustFloorScript,
} from '../tauri/main/services/tavern-helper/floor-script-trust.js';

const PREVIEW_CONTAINER_CLASS = 'mes-code-preview';
const PREVIEW_FRAME_WRAP_CLASS = 'mes-code-preview-frame-wrap';
const PREVIEW_FRAME_CLASS = 'mes-code-preview-frame';
const PREVIEW_TOGGLE_BUTTON_CLASS = 'mes-code-preview-toggle';
const PREVIEW_RELOCATED_CLASS = 'mes-code-preview-relocated';
const PREVIEW_ACTIVE_HOST_CLASS = 'mes-code-preview-host-active';
const PREVIEW_PLACEHOLDER_CLASS = 'mes-code-preview-placeholder';
const PREVIEW_PENDING_CLASS = 'mes-code-preview-pending';
const PREVIEW_HEIGHT_FALLBACK = 220;
const LAST_MESSAGE_SELECTOR = '.mes.last_mes.swipes_visible, .mes.last_mes';
const EXPAND_ICON_CLASS = 'fa-up-right-and-down-left-from-center';
const RESTORE_ICON_CLASS = 'fa-down-left-and-up-right-to-center';

const HTML_ROOT_PATTERN = /<\s*html[\s>]/i;
const DOCTYPE_PATTERN = /<!doctype\b/i;
const SCRIPT_PATTERN = /<\s*script\b/i;
const STYLE_ELEMENT_PATTERN = /<\s*style(?:\s[^>]*)?>[\s\S]*?<\s*\/\s*style\s*>/gi;
const STYLED_HTML_BLOCK_PATTERN = /<\s*(?:div|section|article|main|table|header|footer|nav|aside|body|svg|form|details|fieldset|figure)(?=[\s/>])/i;
const NON_PREVIEW_CODE_LANGUAGE_PATTERN = /\blanguage-(?:css|scss|sass|less|txt|text|plaintext)\b/i;
/** @type {WeakMap<HTMLElement, PreviewExpansionState>} */
const previewExpansionStates = new WeakMap();
/** @type {HTMLElement | null} */
let activeExpandedPreview = null;

/**
 * @typedef {object} PreviewExpansionState
 * @property {boolean} expanded
 * @property {HTMLButtonElement | null} toggleButton
 * @property {HTMLElement | null} sourceMessageText
 * @property {string} sourceMessageMinHeight
 * @property {HTMLElement | null} sourcePlaceholder
 * @property {HTMLElement | null} targetMessageText
 */

/**
 * Returns true if the snippet pairs a complete `<style>...</style>` block with
 * HTML layout elements outside the style body (common in community status cards).
 * @param {string} sourceCode
 * @returns {boolean}
 */
function hasStyledHtmlCardSnippet(sourceCode) {
    STYLE_ELEMENT_PATTERN.lastIndex = 0;
    if (!STYLE_ELEMENT_PATTERN.test(sourceCode)) {
        return false;
    }
    const outsideStyle = sourceCode.replace(STYLE_ELEMENT_PATTERN, '');
    return STYLED_HTML_BLOCK_PATTERN.test(outsideStyle);
}

/**
 * Returns true if the snippet should be rendered as an interactive frontend preview.
 * @param {string} sourceCode
 * @returns {boolean}
 */
export function isInteractiveHtmlSnippet(sourceCode) {
    if (!sourceCode || typeof sourceCode !== 'string') {
        return false;
    }

    return HTML_ROOT_PATTERN.test(sourceCode)
        || DOCTYPE_PATTERN.test(sourceCode)
        || SCRIPT_PATTERN.test(sourceCode)
        || /<[a-z][^>]*\son[a-z]+\s*=/i.test(sourceCode)
        || hasStyledHtmlCardSnippet(sourceCode);
}

/**
 * Finds the text container of the currently last message.
 * @returns {HTMLElement | null}
 */
function findLastMessageTextContainer() {
    const hostMessage = document.querySelector(LAST_MESSAGE_SELECTOR);
    if (!(hostMessage instanceof HTMLElement)) {
        return null;
    }

    const messageText = hostMessage.querySelector('.mes_text');
    return messageText instanceof HTMLElement ? messageText : null;
}

/**
 * Updates the button icon and tooltip for the current expansion state.
 * @param {PreviewExpansionState | undefined} state
 * @param {boolean} expanded
 * @returns {void}
 */
function updateToggleButtonState(state, expanded) {
    const button = state?.toggleButton;
    if (!(button instanceof HTMLButtonElement)) {
        return;
    }

    button.classList.toggle('active', expanded);
    button.title = expanded
        ? 'Restore preview to original message'
        : 'Replace last message with this preview';
    button.innerHTML = `<i class="fa-solid ${expanded ? RESTORE_ICON_CLASS : EXPAND_ICON_CLASS}"></i>`;
}

/**
 * Ensures expansion state exists for the container.
 * @param {HTMLElement} container
 * @returns {PreviewExpansionState}
 */
function ensurePreviewExpansionState(container) {
    let state = previewExpansionStates.get(container);
    if (state) {
        return state;
    }

    state = {
        expanded: false,
        toggleButton: null,
        sourceMessageText: null,
        sourceMessageMinHeight: '',
        sourcePlaceholder: null,
        targetMessageText: null,
    };

    previewExpansionStates.set(container, state);
    return state;
}

/**
 * Expands a preview to replace the current last message block.
 * @param {HTMLElement} container
 * @returns {boolean}
 */
function expandPreviewToLastMessage(container) {
    const state = ensurePreviewExpansionState(container);
    if (state.expanded) {
        return true;
    }

    const sourceMessageText = container.closest('.mes_text');
    if (!(sourceMessageText instanceof HTMLElement)) {
        return false;
    }

    const targetMessageText = findLastMessageTextContainer();
    if (!(targetMessageText instanceof HTMLElement)) {
        return false;
    }

    state.sourceMessageText = sourceMessageText;
    state.sourceMessageMinHeight = sourceMessageText.style.minHeight || '';

    const sourceParent = container.parentElement;
    const targetMessageBlock = targetMessageText.parentElement;
    if (!(sourceParent instanceof HTMLElement) || !(targetMessageBlock instanceof HTMLElement)) {
        return false;
    }

    const placeholder = document.createElement('div');
    placeholder.className = PREVIEW_PLACEHOLDER_CLASS;
    placeholder.hidden = true;
    sourceParent.insertBefore(placeholder, container);

    state.sourcePlaceholder = placeholder;
    state.targetMessageText = targetMessageText;

    sourceMessageText.style.minHeight = '';
    const targetSiblings = [...targetMessageBlock.childNodes];
    targetMessageBlock.insertBefore(container, targetSiblings[targetSiblings.indexOf(targetMessageText) + 1] ?? null);

    const hostMessage = targetMessageText.closest('.mes');
    if (hostMessage instanceof HTMLElement) {
        hostMessage.classList.add(PREVIEW_ACTIVE_HOST_CLASS);
    }

    container.classList.add(PREVIEW_RELOCATED_CLASS);
    state.expanded = true;
    updateToggleButtonState(state, true);
    return true;
}

/**
 * Restores an expanded preview to its original message location.
 * @param {HTMLElement} container
 * @returns {void}
 */
function collapseExpandedPreview(container) {
    const state = previewExpansionStates.get(container);
    if (!state || !state.expanded) {
        return;
    }

    const hostMessage = state.targetMessageText?.closest('.mes');
    if (hostMessage instanceof HTMLElement) {
        hostMessage.classList.remove(PREVIEW_ACTIVE_HOST_CLASS);
    }

    if (state.sourcePlaceholder?.parentNode) {
        state.sourcePlaceholder.parentNode.insertBefore(container, state.sourcePlaceholder);
        state.sourcePlaceholder.remove();
    } else if (state.sourceMessageText instanceof HTMLElement) {
        state.sourceMessageText.append(container);
    }

    if (state.sourceMessageText instanceof HTMLElement) {
        state.sourceMessageText.style.minHeight = state.sourceMessageMinHeight;
    }

    container.classList.remove(PREVIEW_RELOCATED_CLASS);
    state.expanded = false;
    state.sourceMessageText = null;
    state.sourceMessageMinHeight = '';
    state.sourcePlaceholder = null;
    state.targetMessageText = null;

    if (activeExpandedPreview === container) {
        activeExpandedPreview = null;
    }

    updateToggleButtonState(state, false);
}

/**
 * Toggles replacement mode for a preview container.
 * @param {HTMLElement} container
 * @returns {void}
 */
function togglePreviewReplacement(container) {
    const state = ensurePreviewExpansionState(container);
    if (state.expanded) {
        collapseExpandedPreview(container);
        return;
    }

    if (activeExpandedPreview && activeExpandedPreview !== container) {
        collapseExpandedPreview(activeExpandedPreview);
    }

    if (expandPreviewToLastMessage(container)) {
        activeExpandedPreview = container;
    }
}

/**
 * Creates a toggle button to switch preview replacement mode.
 * @param {HTMLElement} container
 * @returns {HTMLButtonElement}
 */
function createPreviewToggleButton(container) {
    const button = document.createElement('button');
    button.type = 'button';
    button.className = PREVIEW_TOGGLE_BUTTON_CLASS;

    const state = ensurePreviewExpansionState(container);
    state.toggleButton = button;
    updateToggleButtonState(state, false);

    button.addEventListener('click', (event) => {
        event.preventDefault();
        event.stopPropagation();
        togglePreviewReplacement(container);
    });

    return button;
}

/**
 * Applies default replacement behavior if enabled.
 * @param {HTMLElement} container
 * @returns {() => void}
 */
function scheduleDefaultReplacement(container, shouldReplaceLastMessageByDefault) {
    if (!shouldReplaceLastMessageByDefault()) {
        return () => {};
    }

    const frameId = requestAnimationFrame(() => {
        if (!shouldReplaceLastMessageByDefault() || !container.isConnected) {
            return;
        }

        const hostMessage = container.closest('.mes');
        if (!(hostMessage instanceof HTMLElement) || !hostMessage.classList.contains('last_mes')) {
            return;
        }

        const state = previewExpansionStates.get(container);
        if (state?.expanded) {
            return;
        }

        togglePreviewReplacement(container);
    });
    return () => cancelAnimationFrame(frameId);
}

/**
 * Resolves the stable character avatar stem (e.g. `Alice.png` -> `Alice`) for the
 * active floor message or character chat, including group member messages.
 *
 * @param {any} stCtx
 * @param {TauriTavernChatRef | undefined} chatRef
 * @param {number} mesid
 * @returns {string | undefined}
 */
function resolveStableCharacterId(stCtx, chatRef, mesid) {
    const stripPng = (raw) => (typeof raw === 'string' && raw.trim() ? raw.trim().replace(/\.png$/i, '') : undefined);
    const msg = Array.isArray(stCtx?.chat) ? stCtx.chat[mesid] : null;
    if (stCtx?.groupId) {
        const fromMsg = stripPng(msg?.original_avatar);
        if (fromMsg) return fromMsg;
        const msgName = typeof msg?.name === 'string' && msg.name.trim() ? msg.name.trim() : stCtx?.name2;
        if (msgName && Array.isArray(stCtx?.characters)) {
            const matched = stCtx.characters.find((c) => c && c.name === msgName && typeof c.avatar === 'string');
            const fromMatched = stripPng(matched?.avatar);
            if (fromMatched) return fromMatched;
        }
    }
    const chIdx = Number(stCtx?.characterId);
    const activeChar = Array.isArray(stCtx?.characters) && Number.isInteger(chIdx) ? stCtx.characters[chIdx] : null;
    const fromActive = stripPng(activeChar?.avatar);
    if (fromActive) return fromActive;
    if (chatRef?.kind === 'character' && typeof chatRef.characterId === 'string' && chatRef.characterId.trim()) {
        return chatRef.characterId.trim().replace(/\.png$/i, '');
    }
    return undefined;
}

/**
 * Builds the active chat context passed into the unified TavernHelper sandbox controller.
 * @param {number} mesid
 * @returns {TauriTavernHelperChatContext}
 */
function resolveFloorChatContext(mesid) {
    const chatRef = globalThis.window?.__TAURITAVERN__?.api?.chat?.current?.ref?.() ?? undefined;
    const stCtx = /** @type {any} */ (globalThis.window)?.SillyTavern?.getContext?.();
    const stableChatId = chatRef?.kind === 'group'
        ? (typeof chatRef.chatId === 'string' && chatRef.chatId.trim() ? chatRef.chatId.trim() : undefined)
        : (typeof stCtx?.chatMetadata?.integrity === 'string' && stCtx.chatMetadata.integrity.trim()
            ? stCtx.chatMetadata.integrity.trim()
            : undefined);
    const presetName = typeof stCtx?.chatCompletionSettings?.preset_settings_openai === 'string'
        && stCtx.chatCompletionSettings.preset_settings_openai.trim()
        ? stCtx.chatCompletionSettings.preset_settings_openai.trim()
        : undefined;
    const characterId = resolveStableCharacterId(stCtx, chatRef, mesid);
    const msg = Array.isArray(stCtx?.chat) ? stCtx.chat[mesid] : null;
    const characterName = (stCtx?.groupId && typeof msg?.name === 'string' && msg.name && !msg.is_user)
        ? msg.name
        : (typeof stCtx?.name2 === 'string' && stCtx.name2 ? stCtx.name2 : undefined);
    const rawSwipeId = msg?.swipe_id;
    const swipeId = typeof rawSwipeId === 'number' && Number.isInteger(rawSwipeId) && rawSwipeId >= 0
        ? rawSwipeId
        : undefined;
    return {
        ...(chatRef ? { chatRef } : {}),
        ...(stableChatId ? { stableChatId } : {}),
        ...(characterId ? { characterId } : {}),
        ...(characterName ? { characterName } : {}),
        ...(typeof stCtx?.name1 === 'string' && stCtx.name1 ? { userName: stCtx.name1 } : {}),
        ...(presetName ? { presetName } : {}),
        messageId: mesid,
        ...(swipeId !== undefined ? { swipeId } : {}),
    };
}

/**
 * Collects a synchronous fallback Local Sync Mirror snapshot from active host state.
 * @param {number} mesid
 */
function resolveFloorInitialMirror(mesid) {
    const stCtx = /** @type {any} */ (globalThis.window)?.SillyTavern?.getContext?.();
    const chat = Array.isArray(stCtx?.chat) ? stCtx.chat : [];
    const lastMessageId = Array.isArray(stCtx?.chat) ? chat.length - 1 : undefined;
    const msg = chat[mesid];
    const swipeId = typeof msg?.swipe_id === 'number' ? msg.swipe_id : 0;
    const msgVars = msg?.swipe_info?.[swipeId]?.extra?.tauritavern?.messageVars
        ?? msg?.extra?.tauritavern?.messageVars
        ?? msg?.variables?.[swipeId]
        ?? {};
    const cleanMsgVars = msgVars && typeof msgVars === 'object' ? msgVars : {};
    return {
        revision: 0,
        messageId: mesid,
        lastMessageId,
        swipeId,
        variables: {
            global: stCtx?.extensionSettings?.variables?.global && typeof stCtx.extensionSettings.variables.global === 'object'
                ? stCtx.extensionSettings.variables.global
                : {},
            preset: {},
            character: {},
            chat: stCtx?.chatMetadata?.variables && typeof stCtx.chatMetadata.variables === 'object'
                ? stCtx.chatMetadata.variables
                : {},
            message: cleanMsgVars,
            latestMessage: cleanMsgVars,
            messageById: msg ? { [String(mesid)]: cleanMsgVars } : {},
            script: {},
            extension: {},
        },
        worldbooks: {
            names: [],
            globalNames: [],
            charBooks: { primary: null, additional: [] },
            chatBookName: null,
        },
    };
}

/**
 * Projects a complete backend `getContextSnapshot` DTO into a fully hydrated
 * pre-execution Local Sync Mirror so synchronous `getVariables()` never returns a Promise.
 *
 * @param {Record<string, any> | null} snapshot
 * @param {Record<string, any>} fallbackMirror
 * @param {number} mesid
 */
function buildMirrorFromContextSnapshot(snapshot, fallbackMirror, mesid) {
    if (!snapshot || typeof snapshot !== 'object') {
        return fallbackMirror;
    }
    const baseVars = fallbackMirror.variables && typeof fallbackMirror.variables === 'object'
        ? fallbackMirror.variables
        : {};
    const messageId = typeof snapshot.messageId === 'number' ? snapshot.messageId : mesid;
    const lastMessageId = typeof snapshot.lastMessageId === 'number'
        ? snapshot.lastMessageId
        : (typeof fallbackMirror.lastMessageId === 'number' ? fallbackMirror.lastMessageId : mesid);
    const messageVars = snapshot.messageVariables && typeof snapshot.messageVariables === 'object'
        ? snapshot.messageVariables
        : (baseVars.message ?? {});
    const latestMessageVars = snapshot.latestMessageVariables && typeof snapshot.latestMessageVariables === 'object'
        ? snapshot.latestMessageVariables
        : messageVars;
    const messageById = {
        ...(baseVars.messageById && typeof baseVars.messageById === 'object' ? baseVars.messageById : {}),
        ...(messageId >= 0 && messageId <= lastMessageId ? { [String(messageId)]: messageVars } : {}),
        ...(lastMessageId >= 0 ? { [String(lastMessageId)]: latestMessageVars } : {}),
        latest: latestMessageVars,
    };
    const swipeId = typeof snapshot.swipeId === 'number'
        ? snapshot.swipeId
        : (typeof fallbackMirror.swipeId === 'number' ? fallbackMirror.swipeId : undefined);
    const latestSwipeId = typeof snapshot.latestSwipeId === 'number'
        ? snapshot.latestSwipeId
        : swipeId;
    return {
        revision: typeof snapshot.revision === 'number' ? snapshot.revision : (fallbackMirror.revision ?? 0),
        messageId,
        lastMessageId,
        ...(swipeId !== undefined ? { swipeId } : {}),
        ...(latestSwipeId !== undefined ? { latestSwipeId } : {}),
        ...(typeof snapshot.characterStorageId === 'string' && snapshot.characterStorageId
            ? { characterId: snapshot.characterStorageId }
            : {}),
        variables: {
            global: snapshot.globalVariables && typeof snapshot.globalVariables === 'object' ? snapshot.globalVariables : (baseVars.global ?? {}),
            preset: snapshot.presetVariables && typeof snapshot.presetVariables === 'object' ? snapshot.presetVariables : {},
            character: snapshot.characterVariables && typeof snapshot.characterVariables === 'object' ? snapshot.characterVariables : {},
            chat: snapshot.variables && typeof snapshot.variables === 'object' ? snapshot.variables : (baseVars.chat ?? {}),
            message: messageVars,
            latestMessage: latestMessageVars,
            messageById,
            script: {},
            extension: {},
        },
        worldbooks: {
            names: Array.isArray(snapshot.worldbookNames) ? snapshot.worldbookNames : [],
            globalNames: Array.isArray(snapshot.globalWorldbookNames) ? snapshot.globalWorldbookNames : [],
            charBooks: snapshot.charWorldbooks && typeof snapshot.charWorldbooks === 'object'
                ? snapshot.charWorldbooks
                : { primary: null, additional: [] },
            chatBookName: snapshot.chatWorldbookName ?? null,
        },
    };
}

/**
 * Manages a real host-DOM declarative overlay container (modal/fullscreen/sidebar backdrop
 * and close header) wrapping `frameWrap` in-place so the sandboxed iframe never reloads
 * and remains strictly isolated.
 *
 * @param {HTMLElement} container
 * @param {HTMLElement} panelEl
 * @param {HTMLElement} frameWrap
 */
function createPreviewOverlayHost(container, panelEl, frameWrap) {
    /** @type {HTMLButtonElement | null} */
    let backdropBtn = null;
    /** @type {HTMLDivElement | null} */
    let headerEl = null;
    let savedContainerStyle = '';
    let savedPanelStyle = '';
    let savedFrameHeight = '';
    let activeMode = null;

    const toCssSize = (value, fallback) => {
        if (typeof value === 'number' && Number.isFinite(value) && value > 0) return `${value}px`;
        if (typeof value === 'string' && value.trim()) return value.trim();
        return fallback;
    };

    const onKeyDown = (event) => {
        if (event.key === 'Escape' && activeMode) {
            event.preventDefault();
            close();
        }
    };

    function close() {
        if (!activeMode) return;
        activeMode = null;
        window.removeEventListener('keydown', onKeyDown);
        backdropBtn?.remove();
        backdropBtn = null;
        headerEl?.remove();
        headerEl = null;
        delete container.dataset.ttOverlayMode;
        panelEl.removeAttribute('role');
        panelEl.removeAttribute('aria-modal');
        panelEl.removeAttribute('aria-label');
        container.style.cssText = savedContainerStyle;
        panelEl.style.cssText = savedPanelStyle;
        frameWrap.style.height = savedFrameHeight || `${PREVIEW_HEIGHT_FALLBACK}px`;
        frameWrap.style.flex = '';
        frameWrap.style.minHeight = '';
    }

    /** @param {{ mode: 'sidebar' | 'floating' | 'fullscreen' | 'closed'; title?: string; width?: string | number; height?: string | number }} req */
    function open(req) {
        if (!req || req.mode === 'closed') {
            close();
            return;
        }
        if (!activeMode) {
            savedContainerStyle = container.style.cssText;
            savedPanelStyle = panelEl.style.cssText;
            savedFrameHeight = frameWrap.style.height;
            window.addEventListener('keydown', onKeyDown);
        }
        activeMode = req.mode;
        container.dataset.ttOverlayMode = req.mode;
        container.style.cssText = 'position:fixed;inset:0;z-index:9999;display:flex;align-items:center;justify-content:center;'
            + 'background:rgba(0,0,0,0.62);padding:16px;box-sizing:border-box;margin:0;';

        if (!backdropBtn) {
            backdropBtn = document.createElement('button');
            backdropBtn.type = 'button';
            backdropBtn.className = 'tt-th-overlay-backdrop';
            backdropBtn.setAttribute('aria-label', 'Close overlay');
            backdropBtn.style.cssText = 'position:absolute;inset:0;width:100%;height:100%;border:0;padding:0;margin:0;background:transparent;cursor:default;';
            backdropBtn.addEventListener('click', close);
            container.prepend(backdropBtn);
        }

        const panelWidth = req.mode === 'fullscreen'
            ? '100%'
            : req.mode === 'sidebar'
                ? toCssSize(req.width, 'min(420px, 92vw)')
                : toCssSize(req.width, 'min(860px, 92vw)');
        const panelHeight = req.mode === 'fullscreen' || req.mode === 'sidebar'
            ? toCssSize(req.height, '100%')
            : toCssSize(req.height, 'min(720px, 85vh)');
        panelEl.setAttribute('role', 'dialog');
        panelEl.setAttribute('aria-modal', 'true');
        panelEl.setAttribute('aria-label', req.title || 'TavernHelper overlay');
        panelEl.style.cssText = `position:relative;z-index:1;display:flex;flex-direction:column;`
            + `width:${panelWidth};height:${panelHeight};max-width:100%;max-height:100%;`
            + `${req.mode === 'sidebar' ? 'margin-left:auto;' : ''}`
            + `background:var(--SmartThemeBlurTintColor,#18181c);border:1px solid rgba(255,255,255,0.16);`
            + `border-radius:${req.mode === 'fullscreen' ? '4px' : '10px'};overflow:hidden;`
            + 'box-shadow:0 20px 60px rgba(0,0,0,0.5);';

        if (!headerEl) {
            headerEl = document.createElement('div');
            headerEl.className = 'tt-th-overlay-header';
            headerEl.style.cssText = 'display:flex;align-items:center;justify-content:space-between;gap:8px;padding:8px 12px;'
                + 'border-bottom:1px solid rgba(255,255,255,0.14);background:var(--SmartThemeBlurTintColor,rgba(24,24,28,0.96));'
                + 'color:var(--SmartThemeBodyColor,#f4f4f5);font-size:13px;font-weight:600;flex-shrink:0;';
            const titleSpan = document.createElement('span');
            titleSpan.className = 'tt-th-overlay-title';
            const closeBtn = document.createElement('button');
            closeBtn.type = 'button';
            closeBtn.className = 'tt-th-overlay-close';
            closeBtn.setAttribute('aria-label', 'Close overlay');
            closeBtn.textContent = '×';
            closeBtn.style.cssText = 'border:1px solid rgba(255,255,255,0.2);border-radius:4px;background:transparent;color:inherit;cursor:pointer;padding:2px 8px;font-size:14px;line-height:1.2;';
            closeBtn.addEventListener('click', close);
            headerEl.append(titleSpan, closeBtn);
            panelEl.prepend(headerEl);
        }
        const titleNode = headerEl.querySelector('.tt-th-overlay-title');
        if (titleNode) titleNode.textContent = req.title || 'Overlay';

        frameWrap.style.flex = '1 1 auto';
        frameWrap.style.minHeight = '0';
        frameWrap.style.height = '100%';
    }

    return { open, close };
}

/**
 * Creates an interactive preview container backed by the unified TavernHelper sandbox runtime.
 * Pre-hydrates `initialMirror` from authoritative `getContextSnapshot(context)` BEFORE mounting
 * the iframe so synchronous `getVariables()` never returns a Promise in production.
 *
 * @param {string} sourceCode
 * @param {number} mesid
 * @returns {{ container: HTMLDivElement; start: () => void; dispose: () => void }}
 */
function createPreviewContainer(sourceCode, mesid) {
    const container = document.createElement('div');
    container.className = PREVIEW_CONTAINER_CLASS;
    container.addEventListener('click', (event) => event.stopPropagation());

    const panelEl = document.createElement('div');
    panelEl.className = 'tt-th-sandbox-panel';

    const frameWrap = document.createElement('div');
    frameWrap.className = PREVIEW_FRAME_WRAP_CLASS;
    frameWrap.style.height = `${PREVIEW_HEIGHT_FALLBACK}px`;

    const overlayHost = createPreviewOverlayHost(container, panelEl, frameWrap);
    const toggleButton = createPreviewToggleButton(container);
    panelEl.append(frameWrap);
    container.append(panelEl, toggleButton);

    /** @type {ReturnType<typeof mountTavernHelperSandbox> | null} */
    let sandbox = null;
    let disposed = false;

    let scriptHash = null;
    let trusted = false;
    let unsubscribe = () => {};
    let generation = 0;
    const trustButton = document.createElement('button');
    trustButton.type = 'button';
    trustButton.className = 'mes-code-preview-trust';

    function toggleTrust() {
        if (disposed || !scriptHash) return;
        try {
            if (trusted) {
                revokeFloorScript(scriptHash);
            } else if (window.confirm(`信任脚本 SHA-256 ${scriptHash.slice(0, 12)}…？\n同源运行可读写宿主页面、聊天和设置，并以你的身份发起请求。授权适用于本设备上使用相同脚本的所有楼层（包括外部脚本地址）。仅信任来源可靠的脚本。`)) {
                trustFloorScript(scriptHash);
            }
        } catch (error) {
            console.error('[HtmlCodePreview] Failed to update script trust:', error);
            window.alert('无法更新脚本信任，请检查本地存储权限。');
        }
    }
    trustButton.addEventListener('click', toggleTrust);

    function offerTrust() {
        if (!scriptHash || trusted || disposed) return;
        const banner = frameWrap.querySelector('.tt-th-violation-banner');
        if (!banner) return;
        const button = document.createElement('button');
        button.type = 'button';
        button.className = 'menu_button';
        button.textContent = '信任并重载';
        button.addEventListener('click', toggleTrust);
        banner.append(button);
    }
    const bridge = globalThis.window?.__tauritavernTavernHelper
        ?? globalThis.window?.__TAURITAVERN__?.api?.tavernHelper
        ?? null;

    /** @param {Record<string, any> | null} snapshot */
    const mountWithSnapshot = (snapshot, context, ticket) => {
        if (disposed || ticket !== generation || !container.isConnected) {
            return;
        }
        const initialMirror = buildMirrorFromContextSnapshot(snapshot, resolveFloorInitialMirror(mesid), mesid);
        const initialContext = snapshot && typeof snapshot === 'object' ? snapshot : undefined;
        sandbox = mountTavernHelperSandbox(/** @type {any} */ ({
            container: frameWrap,
            html: sourceCode,
            trustTier: trusted ? 'trusted' : 'isolated',
            onViolation: offerTrust,
            context,
            getContext: () => resolveFloorChatContext(mesid),
            bridge,
            ...(initialContext ? { initialContext } : {}),
            initialMirror,
            minHeight: PREVIEW_HEIGHT_FALLBACK,
            iframeClassName: PREVIEW_FRAME_CLASS,
            onOverlayRequest: (req) => overlayHost.open(req),
            onOverlayClose: () => overlayHost.close(),
            onOverlaySlotChange: (req) => {
                if (req.mode === 'closed') overlayHost.close();
                else overlayHost.open(req);
            },
            onHeightChange: (nextHeight) => {
                if (container.dataset.ttOverlayMode) return;
                const nextPx = `${Math.max(PREVIEW_HEIGHT_FALLBACK, nextHeight)}px`;
                if (frameWrap.style.height !== nextPx) {
                    frameWrap.style.height = nextPx;
                }
            },
        }));
    };

    const hydrateAndMount = () => {
        if (disposed || !container.isConnected) return;
        const ticket = ++generation;
        trusted = scriptHash !== null && isFloorScriptTrusted(scriptHash);
        trustButton.textContent = trusted ? '已信任 · 撤销' : '信任脚本';
        trustButton.setAttribute('aria-pressed', String(trusted));
        overlayHost.close();
        sandbox?.dispose();
        sandbox = null;
        const context = resolveFloorChatContext(mesid);
        if (typeof bridge?.getContextSnapshot === 'function') {
            void bridge.getContextSnapshot(context)
                .then(
                    (snapshot) => mountWithSnapshot(snapshot, context, ticket),
                    (error) => {
                        console.warn('[HtmlCodePreview] Failed to pre-hydrate context snapshot; falling back to host mirror:', error);
                        mountWithSnapshot(null, context, ticket);
                    },
                );
        } else {
            mountWithSnapshot(null, context, ticket);
        }
    };

    return {
        container,
        async start() {
            try {
                scriptHash = await hashFloorScripts(sourceCode);
            } catch (error) {
                console.warn('[HtmlCodePreview] Cannot verify scripts; using isolation:', error);
            }
            if (disposed || !container.isConnected) return;
            if (scriptHash) {
                toggleButton.before(trustButton);
                unsubscribe = subscribeFloorScriptTrust(scriptHash, hydrateAndMount);
            }
            hydrateAndMount();
        },
        dispose() {
            if (disposed) return;
            disposed = true;
            unsubscribe();
            overlayHost.close();
            sandbox?.dispose();
            sandbox = null;
        },
    };
}

/** @param {HTMLElement} preBlock @param {number} mesid @param {() => boolean} shouldReplaceLastMessageByDefault */
function activatePreview(preBlock, mesid, shouldReplaceLastMessageByDefault) {
    const codeBlock = preBlock.querySelector('code');
    const sourceCode = codeBlock?.textContent ?? '';
    const preview = createPreviewContainer(sourceCode, mesid);
    const { container } = preview;
    const sourceWasHidden = preBlock.hidden === true;
    let cancelDefaultReplacement = () => {};
    try {
        preBlock.before(container);
        preBlock.hidden = true;
        preview.start();
        cancelDefaultReplacement = scheduleDefaultReplacement(container, shouldReplaceLastMessageByDefault);
    } catch (error) {
        cancelDefaultReplacement();
        preview.dispose();
        container.remove();
        preBlock.hidden = sourceWasHidden;
        throw error;
    }
    let disposed = false;

    return () => {
        if (disposed) {
            return;
        }
        disposed = true;
        cancelDefaultReplacement();
        collapseExpandedPreview(container);
        preview.dispose();
        container.remove();
        preBlock.hidden = sourceWasHidden;
        previewExpansionStates.delete(container);
    };
}

/** @param {HTMLElement} messageElement */
function releaseRelocatedPreviewForMessage(messageElement) {
    const container = activeExpandedPreview;
    if (!(container instanceof HTMLElement)) {
        return;
    }
    const state = previewExpansionStates.get(container);
    const sourceMessage = state?.sourceMessageText?.closest('.mes');
    const targetMessage = state?.targetMessageText?.closest('.mes');
    if (sourceMessage === messageElement || targetMessage === messageElement || container.closest('.mes') === messageElement) {
        collapseExpandedPreview(container);
    }
}

/**
 * First-party ChatSurface participant. Runtime claims remain inert until the
 * host grants activation after the message is connected.
 *
 * @param {{
 *   decorateCodeBlocks: (element: HTMLElement) => void;
 *   releaseCodeBlocks: (element: HTMLElement) => void;
 *   isEnabled: () => boolean;
 *   isSuppressed: () => boolean;
 *   shouldReplaceLastMessageByDefault: () => boolean;
 * }} deps
 */
export function createHtmlCodePreviewParticipant({
    decorateCodeBlocks,
    releaseCodeBlocks,
    isEnabled,
    isSuppressed,
    shouldReplaceLastMessageByDefault,
}) {
    if ([decorateCodeBlocks, releaseCodeBlocks, isEnabled, isSuppressed, shouldReplaceLastMessageByDefault]
        .some(callback => typeof callback !== 'function')) {
        throw new TypeError('HTML code preview participant requires code decoration callbacks');
    }

    const didCommitContent = ({ element }) => {
        decorateCodeBlocks(element);
        return () => {
            releaseRelocatedPreviewForMessage(element);
            releaseCodeBlocks(element);
        };
    };

    return Object.freeze({
        id: 'tauritavern/html-code-preview',
        protocolVersion: 1,
        prepareContent({ mesid, content }, claims) {
            if (!isEnabled() || isSuppressed()) {
                return;
            }
            for (const codeBlock of content.querySelectorAll('pre code')) {
                const preBlock = codeBlock.parentElement;
                if (!(preBlock instanceof HTMLElement) || !preBlock.matches('pre')) {
                    continue;
                }
                if (NON_PREVIEW_CODE_LANGUAGE_PATTERN.test(codeBlock.className)) {
                    continue;
                }
                if (!isInteractiveHtmlSnippet(codeBlock.textContent ?? '')) {
                    continue;
                }
                const sourceWasHidden = preBlock.hidden === true;
                const pending = document.createElement('div');
                pending.className = PREVIEW_PENDING_CLASS;
                pending.textContent = 'Interactive preview paused';
                preBlock.before(pending);
                preBlock.hidden = true;
                claims.claim(preBlock, ({ source, element, mesid: activeMesid }) => {
                    pending.remove();
                    releaseCodeBlocks(/** @type {HTMLElement} */ (source));
                    const effectiveMesid = typeof activeMesid === 'number' && Number.isInteger(activeMesid)
                        ? activeMesid
                        : mesid;
                    let disposePreview;
                    try {
                        disposePreview = activatePreview(
                            /** @type {HTMLElement} */ (source),
                            effectiveMesid,
                            shouldReplaceLastMessageByDefault,
                        );
                    } catch (error) {
                        preBlock.hidden = sourceWasHidden;
                        decorateCodeBlocks(element);
                        throw error;
                    }
                    return () => {
                        disposePreview();
                        if (element.isConnected) {
                            preBlock.hidden = true;
                            preBlock.before(pending);
                            decorateCodeBlocks(element);
                        }
                    };
                });
            }
        },
        didMount({ element }) {
            return () => releaseRelocatedPreviewForMessage(element);
        },
        didCommitContent,
    });
}

/** @param {Parameters<typeof createHtmlCodePreviewParticipant>[0]} deps */
export function registerHtmlCodePreviewParticipant(deps) {
    return getChatSurfaceParticipantRegistry().register(createHtmlCodePreviewParticipant(deps));
}
