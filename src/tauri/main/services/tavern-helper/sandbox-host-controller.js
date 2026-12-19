// @ts-check

import {
    HANDSHAKE_PORT_TYPE,
    HANDSHAKE_READY_TYPE,
    TAVERN_HELPER_EVENTS,
    TAVERN_HELPER_SANDBOX_ATTR,
    TavernHelperSandboxViolationError,
    collectSmartThemeCssVars,
    createSessionNonce,
} from './protocol.js';
import { buildTavernHelperSrcdoc } from './sandbox-prelude.js';

const DEFAULT_MIN_HEIGHT_PX = 120;

/**
 * @typedef {object} TavernHelperPopupRequest
 * @property {string} content
 * @property {string | number} type
 * @property {string} inputValue
 * @property {{ okButton?: string; cancelButton?: string }} [options]
 */

/**
 * @typedef {object} MountTavernHelperSandboxOptions
 * @property {HTMLElement} container
 * @property {string} html
 * @property {TauriTavernHelperChatContext} [context]
 * @property {TauriTavernHelperApi | null} [bridge]
 * @property {Record<string, unknown>} [initialContext]
 * @property {number} [minHeight]
 * @property {string} [iframeClassName]
 * @property {(heightPx: number) => void} [onHeightChange]
 * @property {(violation: { code: string; message: string; operation: string }) => void} [onViolation]
 * @property {(req: TavernHelperPopupRequest) => Promise<unknown>} [onPopup]
 * @property {(context: TauriTavernHelperChatContext) => Promise<void>} [onSaveChat]
 * @property {(context: TauriTavernHelperChatContext) => Promise<void>} [onSaveMetadata]
 */

/**
 * Single unified host controller for controlled floor sandbox iframes.
 * Reused by both `<TavernHelperSandboxFrame />` (React 19) and `ChatSurface` participants.
 *
 * @param {MountTavernHelperSandboxOptions} options
 */
export function mountTavernHelperSandbox(options) {
    const {
        container,
        html,
        context = {},
        bridge = globalThis.window?.__TAURITAVERN__?.api?.tavernHelper ?? null,
        initialContext = {},
        minHeight = DEFAULT_MIN_HEIGHT_PX,
        iframeClassName = 'tt-th-sandbox-frame',
        onHeightChange,
        onViolation,
        onPopup,
        onSaveChat,
        onSaveMetadata,
    } = options;

    const sessionNonce = createSessionNonce();
    let nonceConsumed = false;
    let disposed = false;
    /** @type {MessagePort | null} */
    let hostPort = null;
    /** @type {Set<string>} */
    const activeFloorGenerations = new Set();
    let suppressEchoDepth = 0;
    let snapshotRevision = 0;
    let appliedSnapshotRevision = 0;
    /** @type {HTMLElement | null} */
    let bannerEl = null;

    const iframe = document.createElement('iframe');
    iframe.className = iframeClassName;
    iframe.referrerPolicy = 'no-referrer';
    iframe.setAttribute('sandbox', TAVERN_HELPER_SANDBOX_ATTR);
    iframe.title = 'TavernHelper sandboxed card';
    iframe.style.width = '100%';
    iframe.style.border = '0';
    iframe.style.height = `${Math.max(DEFAULT_MIN_HEIGHT_PX, minHeight)}px`;

    /** @param {{ code: string; message: string; operation: string }} violation */
    function surfaceViolation(violation) {
        if (disposed) return;
        if (!bannerEl) {
            bannerEl = document.createElement('div');
            bannerEl.className = 'tt-th-violation-banner';
            bannerEl.setAttribute('role', 'alert');
            bannerEl.style.cssText = 'padding:8px 12px;margin-bottom:6px;border-radius:6px;'
                + 'background:rgba(180,35,24,0.16);border:1px solid rgba(240,68,56,0.45);'
                + 'color:var(--SmartThemeBodyColor,#fff);font-size:12px;line-height:1.4;';
            container.prepend(bannerEl);
        }
        bannerEl.textContent = `[${violation.code}] ${violation.message}`;
        onViolation?.(violation);
    }

    /**
     * @param {string} method
     * @param {Record<string, any>} params
     */
    async function dispatchRpc(method, params) {
        if (method === 'callGenericPopup') {
            if (typeof params.content !== 'string') {
                throw new TavernHelperSandboxViolationError(
                    'callGenericPopup only accepts plain text content; DOM nodes are forbidden.',
                    { operation: 'callGenericPopup' },
                );
            }
            if (typeof onPopup === 'function') {
                return onPopup(/** @type {TavernHelperPopupRequest} */ (params));
            }
            if (params.type === 'confirm' || params.type === 2) {
                return Boolean(globalThis.window?.confirm?.(params.content));
            }
            if (params.type === 'input' || params.type === 3) {
                return globalThis.window?.prompt?.(params.content, params.inputValue ?? '') ?? null;
            }
            globalThis.window?.alert?.(params.content);
            return true;
        }

        if (!bridge) {
            throw new Error(`TavernHelper host bridge is unavailable for RPC \`${method}\``);
        }

        switch (method) {
            case 'getVariables':
                return (await bridge.getVariables(context, params.option)).variables;
            case 'replaceVariables':
                return (await bridge.replaceVariables(context, params.variables ?? {}, params.option)).variables;
            case 'insertOrAssignVariables':
                return (await bridge.insertOrAssignVariables(context, params.variables ?? {}, params.option)).variables;
            case 'deleteVariable':
                return (await bridge.deleteVariable(context, params.path, params.option)).variables;
            case 'getLorebookNames':
                return bridge.getLorebookNames();
            case 'getCharLorebooks':
                return bridge.getCharLorebooks(
                    String(params.options?.name ?? context.characterName ?? ''),
                );
            case 'getCurrentCharPrimaryLorebook':
                return bridge.getCurrentCharPrimaryLorebook(String(context.characterName ?? ''));
            case 'getLorebookEntries':
                return bridge.getLorebookEntries(params.book, params.filter ?? undefined);
            case 'setLorebookEntries':
                return bridge.setLorebookEntries(params.book, params.entries ?? []);
            case 'createLorebookEntries':
                return bridge.createLorebookEntries(params.book, params.entries ?? []);
            case 'deleteLorebookEntries':
                return bridge.deleteLorebookEntries(params.book, params.uids ?? []);
            case 'getChatMessages':
                return bridge.getChatMessages(context, params.range, params.options);
            case 'setChatMessages': {
                const res = await bridge.setChatMessages(context, params.messages ?? []);
                await pushContextSnapshot({ propagateError: true });
                return res;
            }
            case 'createChatMessages': {
                const res = await bridge.createChatMessages(context, params.messages ?? []);
                await pushContextSnapshot({ propagateError: true });
                return res;
            }
            case 'deleteChatMessages': {
                const res = await bridge.deleteChatMessages(context, params.ids ?? []);
                await pushContextSnapshot({ propagateError: true });
                return res;
            }
            case 'getLastMessageId':
                return bridge.getLastMessageId(context);
            case 'getTavernRegexes':
                return bridge.getTavernRegexes(context, params.query);
            case 'replaceTavernRegexes':
                return bridge.replaceTavernRegexes(context, params.scope ?? 'global', params.regexes ?? []);
            case 'formatAsTavernRegexedString':
                return bridge.formatAsTavernRegexedString(context, params.request);
            case 'eventEmit':
                suppressEchoDepth += 1;
                try {
                    bridge.emitEvent(params.type, ...(Array.isArray(params.args) ? params.args : []));
                } finally {
                    suppressEchoDepth -= 1;
                }
                return true;
            case 'generate':
            case 'generateRaw': {
                const cfg = params.config ?? {};
                const genId = typeof cfg.generationId === 'string' ? cfg.generationId : undefined;
                if (genId) activeFloorGenerations.add(genId);
                try {
                    const runner = method === 'generateRaw' ? bridge.generateRaw : bridge.generate;
                    return await runner(context, cfg, (chunk) => {
                        if (!disposed && hostPort) {
                            hostPort.postMessage({
                                type: 'stream_chunk',
                                generationId: chunk.generationId,
                                token: chunk.token,
                                fullText: chunk.fullText,
                            });
                        }
                    });
                } finally {
                    if (genId) activeFloorGenerations.delete(genId);
                }
            }
            case 'stopGenerationById':
                return bridge.stopGenerationById(params.generationId);
            case 'stopAllGeneration':
                return bridge.stopAllGeneration();
            case 'substituteParams':
                return bridge.substituteParams(context, params.text);
            case 'saveChat': {
                if (typeof onSaveChat === 'function') {
                    await onSaveChat(context);
                    return true;
                }
                if (typeof bridge.saveChat === 'function') {
                    await bridge.saveChat(context);
                    return true;
                }
                throw new TavernHelperSandboxViolationError(
                    'SillyTavern.getContext().saveChat() requires a real host chat persistence handler.',
                    { operation: 'saveChat' },
                );
            }
            case 'saveMetadata': {
                if (typeof onSaveMetadata === 'function') {
                    await onSaveMetadata(context);
                    return true;
                }
                if (typeof bridge.saveMetadata === 'function') {
                    await bridge.saveMetadata(context);
                    return true;
                }
                throw new TavernHelperSandboxViolationError(
                    'SillyTavern.getContext().saveMetadata() requires a real host metadata persistence handler.',
                    { operation: 'saveMetadata' },
                );
            }
            case 'triggerSlash': {
                const res = await bridge.triggerSlash(context, params.command);
                if (res?.mutatedChat) {
                    await pushContextSnapshot({ propagateError: true });
                }
                return res;
            }
            default:
                throw new Error(`Unsupported TavernHelper RPC method: ${method}`);
        }
    }

    /** @param {MessageEvent} event */
    function onPortMessage(event) {
        if (disposed) return;
        const msg = event.data;
        if (!msg || typeof msg !== 'object') return;

        if (msg.type === 'resize') {
            const nextHeight = Number(msg.height);
            if (Number.isFinite(nextHeight) && nextHeight > 0) {
                const clamped = Math.max(minHeight, Math.ceil(nextHeight));
                iframe.style.height = `${clamped}px`;
                onHeightChange?.(clamped);
            }
            return;
        }

        if (msg.type === 'violation') {
            surfaceViolation({
                code: String(msg.code ?? 'TAVERN_HELPER_SANDBOX_VIOLATION'),
                message: String(msg.message ?? 'Sandbox violation'),
                operation: String(msg.operation ?? ''),
            });
            return;
        }

        if (msg.type === 'rpc' && typeof msg.id === 'number' && typeof msg.method === 'string') {
            void dispatchRpc(msg.method, msg.params ?? {}).then(
                (result) => {
                    if (!disposed && hostPort) {
                        hostPort.postMessage({ type: 'rpc_res', id: msg.id, ok: true, result });
                    }
                },
                (error) => {
                    const errObj = error instanceof Error ? error : new Error(String(error));
                    if (errObj instanceof TavernHelperSandboxViolationError) {
                        surfaceViolation({
                            code: errObj.code,
                            message: errObj.message,
                            operation: errObj.operation || msg.method,
                        });
                    }
                    if (!disposed && hostPort) {
                        hostPort.postMessage({
                            type: 'rpc_res',
                            id: msg.id,
                            ok: false,
                            error: errObj.message,
                            errorName: errObj.name,
                            errorCode: /** @type {any} */ (errObj).code ?? '',
                        });
                    }
                },
            );
        }
    }

    /**
     * Fetches a fresh read-only context snapshot from Rust with a monotonic revision number.
     * Out-of-order stale responses are dropped; sync failures are surfaced visibly rather than
     * silently swallowed.
     *
     * @param {{ propagateError?: boolean }} [opts]
     */
    async function pushContextSnapshot({ propagateError = false } = {}) {
        if (disposed || !hostPort || !bridge || typeof bridge.getContextSnapshot !== 'function' || !context.chatRef) {
            return;
        }
        const revision = ++snapshotRevision;
        try {
            const snapshot = await bridge.getContextSnapshot(context);
            if (disposed || !hostPort || revision < appliedSnapshotRevision) {
                return;
            }
            appliedSnapshotRevision = revision;
            hostPort.postMessage({ type: 'context_sync', revision, snapshot });
        } catch (error) {
            if (!disposed && revision >= appliedSnapshotRevision) {
                const message = error instanceof Error ? error.message : String(error);
                surfaceViolation({
                    code: 'TAVERN_HELPER_CONTEXT_SYNC_FAILED',
                    message: `Failed to synchronize TavernHelper context snapshot: ${message}`,
                    operation: 'context_sync',
                });
            }
            if (propagateError) {
                throw error;
            }
        }
    }

    /** @param {MessageEvent} event */
    function onWindowMessage(event) {
        if (disposed || nonceConsumed) return;
        if (event.source !== iframe.contentWindow) return;
        const data = event.data;
        if (!data || data.type !== HANDSHAKE_READY_TYPE || data.nonce !== sessionNonce) return;

        nonceConsumed = true;
        window.removeEventListener('message', onWindowMessage);

        const channel = new MessageChannel();
        hostPort = channel.port1;
        hostPort.onmessage = onPortMessage;
        hostPort.start();
        iframe.contentWindow?.postMessage(
            { type: HANDSHAKE_PORT_TYPE, nonce: sessionNonce },
            '*',
            [channel.port2],
        );

        // Push fresh read-only context snapshot from Rust once port is connected.
        void pushContextSnapshot({ propagateError: false });
    }

    window.addEventListener('message', onWindowMessage);

    const unsubscribeBridgeEvents = bridge && typeof bridge.subscribeEvents === 'function'
        ? bridge.subscribeEvents('*', (evt) => {
            if (disposed || !hostPort || suppressEchoDepth > 0) return;
            if (
                evt.type === TAVERN_HELPER_EVENTS.STREAM_TOKEN_RECEIVED
                && activeFloorGenerations.has(String(evt.args?.[1] ?? ''))
            ) {
                return;
            }
            hostPort.postMessage({
                type: 'event',
                eventType: evt.type,
                args: evt.args,
            });
        })
        : () => {};

    const themeVars = collectSmartThemeCssVars();
    iframe.srcdoc = buildTavernHelperSrcdoc({
        html,
        sessionNonce,
        themeVars,
        initialContext,
    });
    container.append(iframe);

    return {
        iframe,
        /** @param {Record<string, string>} [nextVars] */
        updateThemeVars(nextVars = collectSmartThemeCssVars()) {
            if (!disposed && hostPort) {
                hostPort.postMessage({ type: 'theme', vars: nextVars });
            }
        },
        /**
         * @param {string} eventType
         * @param {unknown[]} args
         */
        emitEvent(eventType, args = []) {
            if (!disposed && hostPort) {
                hostPort.postMessage({ type: 'event', eventType, args });
            }
        },
        dispose() {
            if (disposed) return;
            disposed = true;
            window.removeEventListener('message', onWindowMessage);
            unsubscribeBridgeEvents();
            if (bridge && activeFloorGenerations.size > 0) {
                for (const genId of activeFloorGenerations) {
                    void bridge.stopGenerationById(genId).catch(() => {});
                }
                activeFloorGenerations.clear();
            }
            if (hostPort) {
                hostPort.onmessage = null;
                hostPort.close();
                hostPort = null;
            }
            if (bannerEl) {
                bannerEl.remove();
                bannerEl = null;
            }
            iframe.srcdoc = '';
            iframe.removeAttribute('srcdoc');
            iframe.remove();
        },
    };
}
