import { getChatSurfaceParticipantRegistry } from '../tauri/main/services/chat-surface/runtime.js';
import { setRuntimeBox } from '../tauri/main/adapters/chat-surface/runtime-proximity.js';
import { mountCodePreviewSandbox } from '../tauri/main/services/code-preview/code-preview-sandbox.js';
import {
    hashFloorScripts, isFloorScriptTrusted, revokeFloorScript, subscribeFloorScriptTrust, trustFloorScript,
} from '../tauri/main/services/code-preview/floor-script-trust.js';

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
const previewRefreshChecks = new WeakMap();

/** @param {HTMLElement} live @param {HTMLElement} next @param {readonly any[]} participants */
export function canReuseMessageDisplay(live, next, participants) {
    // Unknown participants may change their claims even with identical formatted HTML.
    if (participants.some(p => p.id !== 'tauritavern/html-code-preview' && p.id !== 'tt-message-style-dedup')) return false;
    const source = live.querySelector('pre');
    if (!source) return !live.querySelector('iframe, style, input, textarea, select, audio, video') && live.isEqualNode(next);
    return previewRefreshChecks.get(source)?.(next) === true;
}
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
 * Creates an interactive preview container backed by the code-preview sandbox runtime.
 *
 * @param {string} sourceCode
 * @returns {{ container: HTMLDivElement; start: () => Promise<void>; dispose: () => void }}
 */
function createPreviewContainer(sourceCode) {
    const container = document.createElement('div');
    container.className = PREVIEW_CONTAINER_CLASS;
    container.addEventListener('click', (event) => event.stopPropagation());

    const frameWrap = document.createElement('div');
    frameWrap.className = PREVIEW_FRAME_WRAP_CLASS;
    frameWrap.style.height = `${PREVIEW_HEIGHT_FALLBACK}px`;

    const toggleButton = createPreviewToggleButton(container);
    container.append(frameWrap, toggleButton);

    /** @type {ReturnType<typeof mountCodePreviewSandbox> | null} */
    let sandbox = null;
    let disposed = false;

    let scriptHash = null;
    let trusted = false;
    let unsubscribe = () => {};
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

    const mountPreview = () => {
        if (disposed || !container.isConnected) return;
        trusted = scriptHash !== null && isFloorScriptTrusted(scriptHash);
        trustButton.textContent = trusted ? '已信任 · 撤销' : '信任脚本';
        trustButton.setAttribute('aria-pressed', String(trusted));
        sandbox?.dispose();
        sandbox = null;
        sandbox = mountCodePreviewSandbox({
            container: frameWrap,
            html: sourceCode,
            trustTier: trusted ? 'trusted' : 'isolated',
            minHeight: PREVIEW_HEIGHT_FALLBACK,
            iframeClassName: PREVIEW_FRAME_CLASS,
            onHeightChange: (nextHeight) => {
                const nextPx = `${Math.max(PREVIEW_HEIGHT_FALLBACK, nextHeight)}px`;
                if (frameWrap.style.height !== nextPx) {
                    frameWrap.style.height = nextPx;
                }
            },
        });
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
                unsubscribe = subscribeFloorScriptTrust(scriptHash, mountPreview);
            }
            mountPreview();
        },
        dispose() {
            if (disposed) return;
            disposed = true;
            unsubscribe();
            sandbox?.dispose();
            sandbox = null;
        },
    };
}

/** @param {HTMLElement} preBlock @param {() => boolean} shouldReplaceLastMessageByDefault */
function activatePreview(preBlock, shouldReplaceLastMessageByDefault) {
    const codeBlock = preBlock.querySelector('code');
    const sourceCode = codeBlock?.textContent ?? '';
    const preview = createPreviewContainer(sourceCode);
    const { container } = preview;
    const sourceWasHidden = preBlock.hidden === true;
    let cancelDefaultReplacement = () => {};
    let observer;
    try {
        preBlock.before(container);
        setRuntimeBox(preBlock, container);
        preBlock.hidden = true;
        const root = container.closest('#chat');
        // Managed rows already have admission control. In classic chats defer
        // only the first start: revisiting a running card must preserve its state.
        if (root && root.getAttribute('data-tt-chat-surface') !== 'bounded'
            && !container.closest('.mes.last_mes') && typeof IntersectionObserver === 'function') {
            observer = new IntersectionObserver(entries => {
                if (!observer || !entries.some(entry => entry.isIntersecting)) return;
                observer.disconnect();
                observer = null;
                void preview.start();
            }, { root, rootMargin: '400px 0px' });
            observer.observe(container);
        } else {
            void preview.start();
        }
        cancelDefaultReplacement = scheduleDefaultReplacement(container, shouldReplaceLastMessageByDefault);
    } catch (error) {
        observer?.disconnect();
        observer = null;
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
        observer?.disconnect();
        observer = null;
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
        prepareContent({ content }, claims) {
            if (!isEnabled() || isSuppressed()) {
                return;
            }
            let originalHtml;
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
                originalHtml ??= content.innerHTML;
                const replaceByDefault = shouldReplaceLastMessageByDefault();
                const sourceWasHidden = preBlock.hidden === true;
                const pending = document.createElement('div');
                pending.className = PREVIEW_PENDING_CLASS;
                pending.textContent = 'Interactive preview paused';
                const showPending = () => {
                    preBlock.hidden = true;
                    preBlock.before(pending);
                    setRuntimeBox(preBlock, pending);
                };
                showPending();
                claims.claim(preBlock, ({ source, element }) => {
                    pending.remove();
                    releaseCodeBlocks(/** @type {HTMLElement} */ (source));
                    let disposePreview;
                    try {
                        disposePreview = activatePreview(
                            /** @type {HTMLElement} */ (source),
                            shouldReplaceLastMessageByDefault,
                        );
                    } catch (error) {
                        preBlock.hidden = sourceWasHidden;
                        decorateCodeBlocks(element);
                        throw error;
                    }
                    previewRefreshChecks.set(source, next => isEnabled() && !isSuppressed()
                        && shouldReplaceLastMessageByDefault() === replaceByDefault && next.innerHTML === originalHtml);
                    return () => {
                        previewRefreshChecks.delete(source);
                        disposePreview();
                        if (element.isConnected) {
                            showPending();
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
