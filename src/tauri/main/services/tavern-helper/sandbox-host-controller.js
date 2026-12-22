// @ts-check

import {
    IFRAME_EVENTS, TAVERN_HELPER_EVENTS,
    TAVERN_HELPER_SANDBOX_ATTR, TAVERN_TRUSTED_SANDBOX_ATTR, TavernHelperSandboxViolationError, buildScopeContext,
    collectSmartThemeCssVars, createSessionNonce, dispatchHostToast, sanitizeToastRequest,
    validateMirrorIdentityAndEpoch,
} from './protocol.js';
import {
    buildSameRevPendingPushMirror, computeInitialPendingScopes, getPendingScopeMatches,
    hasMirrorChatData, isEnvelopeScriptIdentityValid, isRawSnapshotDtoPayload, isRealChatSwitch,
    isScriptMetaOnlyPayload, isStaleMirrorSnapshot, mergeSameRevPendingScopeMirror, readChatDataRevision,
} from './mirror-validation.js';
import {
    DEFAULT_MIN_HEIGHT_PX, applyBoundScriptIdentity, captureBoundScriptIdentity,
    consumeGranularPendingScopes, createRetryableTeardown, createSandboxIframe, createSandboxRpcScheduler,
    getSafeHostPortFacade, isContextBoundWriteRpc, isForeignScriptScope,
    renderViolationBanner, restampQueuedSyncEntry, safeInvokeHostCallback, safePostMessage,
    safeReportSandboxError, selectHandshakeFlushQueue, throwTeardownErrors,
} from './sandbox-host-helpers.js';
import { createSandboxMountLifecycle } from './sandbox-mount-lifecycle.js';
import { buildTavernHelperSrcdoc } from './sandbox-prelude.js';
import { createSandboxRpcDispatcher } from './sandbox-rpc-dispatch.js';

export { sanitizeToastRequest };

/**
 * @typedef {object} TavernHelperPopupRequest
 * @property {string} content
 * @property {string | number} type
 * @property {string} inputValue
 * @property {{ okButton?: string; cancelButton?: string }} [options]
 */

/**
 * @typedef {object} TavernHelperToastRequest
 * @property {'info' | 'success' | 'warning' | 'error' | 'clear'} level
 * @property {string} [message]
 * @property {string} [title]
 * @property {Record<string, unknown>} [options]
 */

/**
 * @typedef {object} TavernHelperOverlaySlotRequest
 * @property {'sidebar' | 'floating' | 'fullscreen' | 'closed'} mode
 * @property {string} [title]
 * @property {string | number} [width]
 * @property {string | number} [height]
 */

/**
 * @typedef {object} MountTavernHelperSandboxOptions
 * @property {HTMLElement} container
 * @property {string} html
 * @property {TauriTavernHelperChatContext} [context]
 * @property {() => TauriTavernHelperChatContext} [getContext]
 * @property {TauriTavernHelperApi | null} [bridge]
 * @property {Record<string, unknown>} [initialContext]
 * @property {Record<string, unknown> | null} [initialMirror]
 * @property {number} [contextEpoch]
 * @property {'isolated' | 'trusted'} [trustTier]
 * @property {string} [sandboxAttr]
 * @property {string} [iframeName]
 * @property {boolean} [headless]
 * @property {number} [minHeight]
 * @property {string} [iframeClassName]
 * @property {(heightPx: number) => void} [onHeightChange]
 * @property {(violation: { code: string; message: string; operation: string }) => void} [onViolation]
 * @property {(req: TavernHelperPopupRequest) => Promise<unknown>} [onPopup]
 * @property {(req: TavernHelperToastRequest) => unknown} [onToast]
 * @property {(context: string, error: unknown) => void} [reportError]
 * @property {(req: TavernHelperOverlaySlotRequest) => unknown} [onOverlayRequest]
 * @property {() => unknown} [onOverlayClose]
 * @property {(req: TavernHelperOverlaySlotRequest) => unknown} [onOverlaySlotChange]
 * @property {(action: 'play' | 'stop', payload: Record<string, unknown>) => Promise<unknown>} [onAudio]
 * @property {(scriptId: string, buttons: Array<Record<string, unknown>>) => Promise<unknown>} [onReplaceScriptButtons]
 * @property {() => Promise<unknown>} [onGetScriptTrees]
 * @property {(trees: unknown, options?: { preserveForeignDataExceptScriptId?: string }) => Promise<unknown>} [onReplaceScriptTrees]
 * @property {Array<string | { scope: TauriTavernScriptScopeKind; ownerId?: string }>} [allowScriptManagementScopes]
 * @property {(context: TauriTavernHelperChatContext) => Promise<void>} [onSaveChat]
 * @property {(context: TauriTavernHelperChatContext) => Promise<void>} [onSaveMetadata]
 * @property {number} [handshakeTimeoutMs]
 * @property {(error: Error) => void} [onMountFailed]
 */

/**
 * Single unified host controller for controlled floor & headless background script iframes.
 * Reused by `<TavernHelperSandboxFrame />` (React 19), `ChatSurface`, and `ScopedScriptRuntime`.
 *
 * @param {MountTavernHelperSandboxOptions} options
 */
export function mountTavernHelperSandbox(options) {
    const {
        container, html, context = {}, getContext,
        bridge = globalThis.window?.__TAURITAVERN__?.api?.tavernHelper ?? null,
        initialContext = {}, initialMirror = null,
        trustTier = 'isolated', sandboxAttr = trustTier === 'trusted' ? TAVERN_TRUSTED_SANDBOX_ATTR : TAVERN_HELPER_SANDBOX_ATTR, iframeName = '', headless = false,
        minHeight = DEFAULT_MIN_HEIGHT_PX, iframeClassName = 'tt-th-sandbox-frame',
        onHeightChange, onViolation, onPopup, onToast, onOverlayRequest, onOverlayClose,
        onOverlaySlotChange, onAudio, onReplaceScriptButtons, onGetScriptTrees, onReplaceScriptTrees,
        allowScriptManagementScopes, onSaveChat, onSaveMetadata, handshakeTimeoutMs, onMountFailed,
    } = options;

    if (trustTier === 'trusted' ? sandboxAttr !== TAVERN_TRUSTED_SANDBOX_ATTR : /\ballow-same-origin\b/i.test(sandboxAttr)) {
        throw new TavernHelperSandboxViolationError(
            'Incompatible TavernHelper sandbox permissions for this trust tier (`allow-same-origin`).',
            { operation: 'mountTavernHelperSandbox' },
        );
    }

    const sessionNonce = createSessionNonce();
    let disposed = false;
    /** @type {TauriTavernHelperChatContext} */
    let currentContext = { ...(context && Object.keys(context).length > 0 ? context : (typeof getContext === 'function' ? (getContext() || {}) : {})) };
    /** @type {Set<string>} */
    const activeFloorGenerations = new Set();
    /** @type {Map<string, HTMLAudioElement>} */
    const activeAudioClips = new Map();
    let suppressEchoDepth = 0;
    let controllerContextEpoch = typeof options.contextEpoch === 'number' && Number.isFinite(options.contextEpoch)
        ? options.contextEpoch : 0;
    let snapshotTransportSeq = 0;
    let appliedSnapshotTransportSeq = 0;
    let mirrorTransportSeq = 0;
    let committedChatDataRevision = Math.max(
        readChatDataRevision(initialMirror),
        readChatDataRevision(initialContext),
    );
    const boundScriptIdentity = captureBoundScriptIdentity(buildScopeContext(currentContext), initialMirror);
    /** @param {TauriTavernHelperChatContext} ctx @returns {Record<string, unknown>} */
    const buildBoundScopeContext = (ctx) => buildScopeContext(applyBoundScriptIdentity(ctx, boundScriptIdentity));
    const pendingScopeHydration = computeInitialPendingScopes(buildBoundScopeContext(currentContext), initialMirror, initialContext);
    let chatSwitchResetArmed = false;
    let pendingIdentitySync = false;
    let pendingIdentityEpoch = controllerContextEpoch;
    let pendingChatSwitchReset = false;
    let preHandshakeQueueSeq = 0;
    /** @type {{ mirror: Record<string, unknown>; reset: boolean; dataRevision?: number; chatDataRevision: number; contextEpoch: number; chatKey: string; presetName: string; characterId: string; queuedSeq: number } | null} */
    let pendingMirrorSync = null;
    /** @type {{ mirror: Record<string, unknown>; contextEpoch: number; chatKey: string; presetName: string; characterId: string; queuedSeq: number } | null} */
    let pendingScriptMetaSync = null;
    /** @type {HTMLElement | null} */
    let bannerEl = null;

    /** @param {string} ctx @param {unknown} error */
    const reportError = (ctx, error) => {
        try { (options.reportError ?? safeReportSandboxError)(ctx, error); } catch { /* ignore */ }
    };
    const teardown = createRetryableTeardown('TauriTavern: TavernHelper sandbox teardown failed', reportError);

    /** @param {Record<string, unknown>} payload */
    const postToSandbox = (payload) => safePostMessage(lifecycle.getPort(), payload, { isDisposed: () => disposed, reportError });

    /** @returns {TauriTavernHelperChatContext} */
    function resolveLiveContext() {
        const dynamic = typeof getContext === 'function' ? getContext() : null;
        return dynamic && typeof dynamic === 'object' ? dynamic : currentContext;
    }

    const iframe = createSandboxIframe({ iframeClassName, sandboxAttr, headless, minHeight });

    /** @param {{ code: string; message: string; operation: string }} violation */
    function surfaceViolation(violation) {
        if (disposed) return;
        if (!headless) {
            try { bannerEl = renderViolationBanner(container, bannerEl, violation); } catch (err) { reportError('renderViolationBanner', err); }
        }
        safeInvokeHostCallback('onViolation', () => onViolation?.(violation), reportError);
    }

    const rpcScheduler = createSandboxRpcScheduler({ postToSandbox, surfaceViolation, isDisposed: () => disposed, reportError });

    /** @param {{ reset?: boolean }} [snapshotOpts] */
    async function pushContextSnapshot(snapshotOpts = {}) {
        const liveContext = resolveLiveContext();
        if (disposed || !lifecycle.getPort() || !bridge || typeof bridge.getContextSnapshot !== 'function' || !liveContext.chatRef) return;
        const transportSeq = ++snapshotTransportSeq;
        const reqEpoch = controllerContextEpoch;
        try {
            const snapshot = await bridge.getContextSnapshot(liveContext);
            if (disposed || !lifecycle.getPort() || !snapshot || typeof snapshot !== 'object' || transportSeq !== snapshotTransportSeq || reqEpoch !== controllerContextEpoch || transportSeq < appliedSnapshotTransportSeq) return;
            const alreadyHasChatData = committedChatDataRevision > 0 || Boolean(pendingMirrorSync && pendingMirrorSync.chatDataRevision > 0);
            const isReset = Boolean(snapshotOpts.reset) && !alreadyHasChatData;
            const liveScope = buildBoundScopeContext(resolveLiveContext());
            const envelope = { type: 'context_sync', transportSeq, contextEpoch: reqEpoch, ...(isReset ? { reset: true } : {}), snapshot };
            if (!validateMirrorIdentityAndEpoch(envelope, liveScope, reqEpoch).ok) return;
            const snapRev = typeof snapshot.revision === 'number' && snapshot.revision >= 0 ? snapshot.revision : undefined;
            const snapMatches = getPendingScopeMatches(snapshot, pendingScopeHydration, liveScope, { isRawSnapshot: true });
            if (!isReset && committedChatDataRevision > 0) {
                if (snapRev === undefined || snapRev < committedChatDataRevision) return;
                if (snapRev === committedChatDataRevision && !snapMatches.any) return;
            }
            appliedSnapshotTransportSeq = transportSeq;
            const snapChatRev = readChatDataRevision(snapshot);
            if (isReset) { committedChatDataRevision = snapChatRev; chatSwitchResetArmed = false; }
            else if (snapChatRev > committedChatDataRevision) { committedChatDataRevision = snapChatRev; chatSwitchResetArmed = false; }
            consumeGranularPendingScopes(pendingScopeHydration, snapMatches);
            postToSandbox(envelope);
        } catch (error) {
            if (!disposed && transportSeq === snapshotTransportSeq && reqEpoch === controllerContextEpoch && transportSeq >= appliedSnapshotTransportSeq) {
                const message = error instanceof Error ? error.message : String(error);
                surfaceViolation({ code: 'TAVERN_HELPER_CONTEXT_SYNC_FAILED', message: `Failed to synchronize TavernHelper context snapshot: ${message}`, operation: 'context_sync' });
            }
        }
    }

    const dispatchRpc = createSandboxRpcDispatcher({
        container, getContext: resolveLiveContext, bridge, activeFloorGenerations, activeAudioClips,
        getHostPort: () => getSafeHostPortFacade(() => lifecycle.getPort(), () => disposed, reportError), isDisposed: () => disposed,
        withSuppressedEcho: (fn) => { suppressEchoDepth += 1; try { fn(); } finally { suppressEchoDepth -= 1; } },
        pushContextSnapshot, onToast, onPopup, onOverlayRequest, onOverlayClose, onOverlaySlotChange,
        onAudio, onReplaceScriptButtons, onGetScriptTrees, onReplaceScriptTrees, allowScriptManagementScopes,
        onSaveChat, onSaveMetadata, reportError,
    });

    /** @param {MessageEvent} event */
    function onPortMessage(event) {
        if (disposed || lifecycle.getLifecycleState() !== 'ready') return;
        const msg = event.data;
        if (!msg || typeof msg !== 'object') return;

        if (msg.type === 'resize' && !headless) {
            const nextHeight = Number(msg.height);
            if (Number.isFinite(nextHeight) && nextHeight > 0) {
                const clamped = Math.max(minHeight, Math.ceil(nextHeight));
                iframe.style.height = `${clamped}px`;
                safeInvokeHostCallback('onHeightChange', () => onHeightChange?.(clamped), reportError);
            }
            return;
        }

        if (msg.type === 'toast') {
            safeInvokeHostCallback('onToast', () => dispatchHostToast(msg, onToast), reportError);
            return;
        }
        if (msg.type === 'violation') {
            surfaceViolation({ code: String(msg.code ?? 'TAVERN_HELPER_SANDBOX_VIOLATION'), message: String(msg.message ?? 'Sandbox violation'), operation: String(msg.operation ?? '') });
            return;
        }

        if (msg.type === 'rpc' && typeof msg.id === 'number' && typeof msg.method === 'string') {
            const reqParams = msg.params && typeof msg.params === 'object' ? msg.params : {};
            const reqContextEpoch = typeof msg.contextEpoch === 'number' && Number.isFinite(msg.contextEpoch)
                ? msg.contextEpoch
                : (typeof reqParams.contextEpoch === 'number' && Number.isFinite(reqParams.contextEpoch) ? reqParams.contextEpoch : undefined);
            const contextBound = isContextBoundWriteRpc(msg.method, reqParams);
            const queuedContext = contextBound ? { ...resolveLiveContext() } : null;
            const queuedScopeSig = queuedContext ? JSON.stringify(buildScopeContext(queuedContext)) : '';
            rpcScheduler.schedule({
                id: msg.id,
                method: msg.method,
                orderedWrite: Boolean(msg.orderedWrite || contextBound),
                runRpc: async (deferPostWrite) => {
                    if (disposed) throw new Error('Sandbox disposed before queued RPC executed');
                    if (contextBound && (
                        reqContextEpoch === undefined
                        || !Number.isFinite(reqContextEpoch)
                        || reqContextEpoch !== controllerContextEpoch
                        || queuedScopeSig !== JSON.stringify(buildScopeContext(resolveLiveContext()))
                    )) {
                        throw new Error('Stale or unversioned sandbox write rejected after context switch');
                    }
                    return dispatchRpc(msg.method, reqParams, { deferPostWrite });
                },
            });
        }
    }

    function flushHandshakeState() {
        const needIdentity = pendingIdentitySync || pendingChatSwitchReset, needChatReset = pendingChatSwitchReset;
        const idSyncEpoch = needIdentity ? pendingIdentityEpoch : controllerContextEpoch;
        const queuedMirror = pendingMirrorSync, queuedScriptMeta = pendingScriptMetaSync;
        pendingIdentitySync = false; pendingChatSwitchReset = false; pendingMirrorSync = null; pendingScriptMetaSync = null;
        const liveScopeCtx = buildBoundScopeContext(resolveLiveContext());
        if (needIdentity) {
            postToSandbox({ type: 'context_identity_sync', replace: true, ...(needChatReset ? { reset: true } : {}), contextEpoch: idSyncEpoch, scopeContext: liveScopeCtx });
        }
        const { validQueuedMirror, validQueuedMeta, flushList, snapshotNeedsReset } = selectHandshakeFlushQueue({
            queuedMirror, queuedScriptMeta, liveScopeCtx, needIdentity, needChatReset, idSyncEpoch, controllerContextEpoch,
        });
        for (const item of flushList) {
            if (item.kind === 'data' && validQueuedMirror) {
                const sendReset = Boolean(validQueuedMirror.reset || needChatReset);
                if (needChatReset || committedChatDataRevision === 0) committedChatDataRevision = validQueuedMirror.chatDataRevision;
                else if (validQueuedMirror.chatDataRevision > committedChatDataRevision) committedChatDataRevision = validQueuedMirror.chatDataRevision;
                if (validQueuedMirror.chatDataRevision > 0 || sendReset) chatSwitchResetArmed = false;
                consumeGranularPendingScopes(pendingScopeHydration, getPendingScopeMatches(validQueuedMirror.mirror, pendingScopeHydration, liveScopeCtx));
                postToSandbox({
                    type: 'mirror_sync', transportSeq: ++mirrorTransportSeq, contextEpoch: validQueuedMirror.contextEpoch, mirror: validQueuedMirror.mirror,
                    ...(sendReset ? { reset: true } : {}),
                    ...(typeof validQueuedMirror.dataRevision === 'number' ? { dataRevision: validQueuedMirror.dataRevision } : {}),
                });
            } else if (item.kind === 'meta' && validQueuedMeta) {
                postToSandbox({ type: 'mirror_sync', transportSeq: ++mirrorTransportSeq, contextEpoch: validQueuedMeta.contextEpoch, mirror: validQueuedMeta.mirror });
            }
        }
        void pushContextSnapshot({ reset: snapshotNeedsReset }).catch((err) => reportError('pushContextSnapshot', err));
    }

    const lifecycle = createSandboxMountLifecycle({
        container, iframe, sessionNonce, trustTier, isDisposed: () => disposed, reportError, surfaceViolation,
        onPortMessage, onHandshakeReady: flushHandshakeState,
        onCleanupFailedMount: () => { try { runRuntimeResourceTeardown(); } catch (err) { reportError('failedMountCleanup', err); } finally { void lifecycle.retryPendingRevokes(); } },
        ...(handshakeTimeoutMs !== undefined ? { handshakeTimeoutMs } : {}),
        ...(onMountFailed ? { onMountFailed } : {}),
    });

    const unsubscribeBridgeEvents = bridge && typeof bridge.subscribeEvents === 'function'
        ? bridge.subscribeEvents('*', (evt) => {
            if (disposed || !lifecycle.getPort() || suppressEchoDepth > 0) return;
            if ((evt.type === TAVERN_HELPER_EVENTS.STREAM_TOKEN_RECEIVED || evt.type === IFRAME_EVENTS.STREAM_TOKEN_RECEIVED_FULLY || evt.type === IFRAME_EVENTS.STREAM_TOKEN_RECEIVED_INCREMENTALLY) && activeFloorGenerations.has(String(evt.args?.[1] ?? ''))) return;
            if (String(evt.type ?? '').trim().toLowerCase() === 'variables_updated') {
                const metaScopeKey = evt.args?.[2] && typeof evt.args[2] === 'object' ? /** @type {any} */ (evt.args[2]).scopeKey : undefined;
                if (isForeignScriptScope(resolveLiveContext(), evt.args?.[1], metaScopeKey)) return;
            }
            postToSandbox({ type: 'event', eventType: evt.type, args: evt.args });
        })
        : () => {};

    const anyBridge = /** @type {Record<string, any> | null} */ (bridge);
    const unsubscribeMirrorSync = anyBridge && typeof anyBridge.onMirrorSync === 'function'
        ? anyBridge.onMirrorSync((/** @type {Record<string, unknown>} */ payload) => {
            if (disposed || !lifecycle.getPort() || !payload || typeof payload !== 'object') return;
            if (isForeignScriptScope(resolveLiveContext(), payload.scope, payload.scopeKey)) return;
            const eventEpoch = typeof payload.contextEpoch === 'number' && Number.isFinite(payload.contextEpoch) ? payload.contextEpoch : controllerContextEpoch;
            if (eventEpoch < controllerContextEpoch) return;
            const liveScope = buildScopeContext(resolveLiveContext());
            const liveChatKey = String(liveScope.chatKey ?? '');
            if (typeof payload.revision === 'number' && payload.revision > committedChatDataRevision && liveChatKey && payload.scopeKey === `chat:${liveChatKey}`) {
                committedChatDataRevision = payload.revision;
            }
            if (liveScope.presetName && payload.scopeKey === `preset:${liveScope.presetName}`) pendingScopeHydration.presetVars = false;
            if (liveScope.characterId && payload.scopeKey === `character:${liveScope.characterId}`) pendingScopeHydration.characterVars = false;
            postToSandbox({ type: 'mirrorSync', ...payload, contextEpoch: eventEpoch });
        })
        : () => {};

    function runRuntimeResourceTeardown() {
        teardown.run((step, errors) => {
            step('winMsg', () => lifecycle.removeWindowListener(), 'removeWindowMessageListener');
            step('unsubBridge', () => unsubscribeBridgeEvents(), 'unsubscribeBridgeEvents');
            step('unsubMirror', () => unsubscribeMirrorSync(), 'unsubscribeMirrorSync');
            for (const [clipId, clip] of Array.from(activeAudioClips.entries())) {
                try { clip.pause(); activeAudioClips.delete(clipId); } catch (err) { reportError('pauseAudioClip', err); errors.push(err); }
            }
            if (!bridge) activeFloorGenerations.clear();
            for (const genId of Array.from(activeFloorGenerations)) {
                try { void Promise.resolve(bridge?.stopGenerationById(genId)).catch((err) => reportError('stopGenerationById', err)); activeFloorGenerations.delete(genId); }
                catch (err) { reportError('stopGenerationById', err); errors.push(err); }
            }
            step('trustedCleanup', () => lifecycle.cleanupTrustedFrame(), 'trustedFrameCleanup');
            if (lifecycle.hasOpenPort()) { try { lifecycle.closePort(); } catch (err) { reportError('closePort', err); errors.push(err); } }
            step('iframeClearSrcdoc', () => lifecycle.clearDocument(), 'clearIframeSrcdoc');
            step('iframeRemove', () => iframe.remove(), 'removeIframe');
        });
    }

    const themeVars = headless ? {} : collectSmartThemeCssVars();
    const srcdocHtml = buildTavernHelperSrcdoc({ html, trustTier, sessionNonce, themeVars, initialContext, initialMirror, scopeContext: buildScopeContext(resolveLiveContext()), iframeName, contextEpoch: controllerContextEpoch });
    lifecycle.mountDocument(srcdocHtml);

    return {
        iframe,
        getLifecycleState: () => lifecycle.getLifecycleState(),
        /** @param {TauriTavernHelperChatContext} nextContext @param {{ contextEpoch?: number; epoch?: number }} [updateOptions] @returns {number | false} */
        updateContext(nextContext, updateOptions) {
            if (disposed || lifecycle.getLifecycleState() === 'failed') return controllerContextEpoch;
            const rawNextCtx = { ...(nextContext || {}) };
            if (!isEnvelopeScriptIdentityValid(rawNextCtx, boundScriptIdentity, false)) return false;
            const optCtxEpoch = typeof updateOptions?.contextEpoch === 'number' && Number.isFinite(updateOptions.contextEpoch) ? updateOptions.contextEpoch : undefined;
            const optEpoch = typeof updateOptions?.epoch === 'number' && Number.isFinite(updateOptions.epoch) ? updateOptions.epoch : undefined;
            if (optCtxEpoch !== undefined && optEpoch !== undefined && optCtxEpoch !== optEpoch) return controllerContextEpoch;
            const incomingEpoch = optCtxEpoch ?? optEpoch;
            if (incomingEpoch !== undefined && incomingEpoch < controllerContextEpoch) return controllerContextEpoch;
            const nextCtx = applyBoundScriptIdentity(rawNextCtx, boundScriptIdentity);
            const prevScopeCtx = buildBoundScopeContext(currentContext), prevSig = JSON.stringify(prevScopeCtx);
            const nextScopeCtx = buildBoundScopeContext(nextCtx);
            const scopeChanged = JSON.stringify(nextScopeCtx) !== prevSig;
            if (scopeChanged) controllerContextEpoch = Math.max(controllerContextEpoch + 1, incomingEpoch ?? 0);
            else if (incomingEpoch !== undefined && incomingEpoch > controllerContextEpoch) controllerContextEpoch = incomingEpoch;
            snapshotTransportSeq += 1;
            currentContext = nextCtx;
            const realChatChanged = isRealChatSwitch(prevScopeCtx, nextScopeCtx);
            if (realChatChanged) {
                committedChatDataRevision = 0; chatSwitchResetArmed = true;
                pendingScopeHydration.presetVars = Boolean(nextScopeCtx.presetName);
                pendingScopeHydration.characterVars = Boolean(nextScopeCtx.characterId);
                pendingScopeHydration.charBooks = Boolean(nextScopeCtx.characterId);
            } else {
                if (nextScopeCtx.presetName !== prevScopeCtx.presetName) pendingScopeHydration.presetVars = Boolean(nextScopeCtx.presetName);
                if (nextScopeCtx.characterId !== prevScopeCtx.characterId) {
                    pendingScopeHydration.characterVars = Boolean(nextScopeCtx.characterId);
                    pendingScopeHydration.charBooks = Boolean(nextScopeCtx.characterId);
                }
            }
            if (scopeChanged || realChatChanged) { pendingMirrorSync = null; pendingScriptMetaSync = null; }
            else {
                pendingMirrorSync = restampQueuedSyncEntry(pendingMirrorSync, controllerContextEpoch);
                pendingScriptMetaSync = restampQueuedSyncEntry(pendingScriptMetaSync, controllerContextEpoch);
            }
            if (lifecycle.getPort()) postToSandbox({ type: 'context_identity_sync', replace: true, contextEpoch: controllerContextEpoch, scopeContext: nextScopeCtx });
            else { pendingIdentitySync = true; pendingIdentityEpoch = controllerContextEpoch; if (realChatChanged) pendingChatSwitchReset = true; }
            return controllerContextEpoch;
        },
        /** @param {Record<string, string>} [nextVars] */
        updateThemeVars(nextVars = collectSmartThemeCssVars()) {
            postToSandbox({ type: 'theme', vars: nextVars });
        },
        /** @param {Record<string, unknown>} mirrorPatch @param {number | { reset?: boolean; dataRevision?: number; revision?: number; contextEpoch?: number; epoch?: number }} [optionsOrRevision] */
        syncMirror(mirrorPatch, optionsOrRevision) {
            if (disposed || lifecycle.getLifecycleState() === 'failed' || !mirrorPatch || typeof mirrorPatch !== 'object') return;
            const opts = optionsOrRevision && typeof optionsOrRevision === 'object' ? optionsOrRevision : {};
            const curScope = buildBoundScopeContext(resolveLiveContext());
            const validation = validateMirrorIdentityAndEpoch(mirrorPatch, curScope, controllerContextEpoch, opts);
            if (!validation.ok) return;
            const patch = /** @type {Record<string, any>} */ (mirrorPatch);
            const explicitDataRev = typeof optionsOrRevision === 'number'
                ? optionsOrRevision : (typeof opts.dataRevision === 'number' ? opts.dataRevision : (typeof opts.revision === 'number' ? opts.revision : undefined));
            const dataRevision = explicitDataRev !== undefined ? explicitDataRev : (typeof patch.revision === 'number' ? patch.revision : undefined);
            const requestedReset = Boolean(opts.reset || patch.reset);
            const epochAdvances = validation.epoch !== undefined && validation.epoch > controllerContextEpoch;
            const effectiveBaseRev = Math.max(committedChatDataRevision, pendingMirrorSync ? pendingMirrorSync.chatDataRevision : 0);
            const authorizedReset = Boolean(requestedReset && (chatSwitchResetArmed || effectiveBaseRev === 0));
            const scriptMetaOnly = isScriptMetaOnlyPayload(patch) && !requestedReset;
            if (requestedReset && !authorizedReset && !hasMirrorChatData(patch) && !scriptMetaOnly) return;
            const isRaw = isRawSnapshotDtoPayload(patch, false);
            const pendingMatches = getPendingScopeMatches(patch, pendingScopeHydration, curScope, { isRawSnapshot: isRaw });
            if (isStaleMirrorSnapshot(patch, dataRevision, effectiveBaseRev, authorizedReset, { pendingScopes: pendingScopeHydration, epochAdvances, expectedScopeCtx: curScope, isRawSnapshot: isRaw })) return;
            if (epochAdvances && validation.epoch !== undefined) { controllerContextEpoch = validation.epoch; snapshotTransportSeq += 1; }
            const curChatKey = String(curScope.chatKey ?? ''), curPreset = String(curScope.presetName ?? ''), curChar = String(curScope.characterId ?? '');
            const isSameRevPending = Boolean(!authorizedReset && !scriptMetaOnly && effectiveBaseRev > 0 && typeof dataRevision === 'number' && dataRevision === effectiveBaseRev && pendingMatches.any);
            const safeMirror = isSameRevPending
                ? buildSameRevPendingPushMirror(patch, pendingMatches, controllerContextEpoch, curScope, dataRevision, { isRawSnapshot: isRaw })
                : (!authorizedReset && patch.reset ? (() => { const c = { ...patch }; delete c.reset; return c; })() : mirrorPatch);
            if (!lifecycle.getPort()) {
                if (scriptMetaOnly) {
                    pendingScriptMetaSync = { mirror: safeMirror, contextEpoch: controllerContextEpoch, chatKey: curChatKey, presetName: curPreset, characterId: curChar, queuedSeq: ++preHandshakeQueueSeq };
                    return;
                }
                const sameQueueScope = Boolean(pendingMirrorSync && pendingMirrorSync.chatKey === curChatKey && pendingMirrorSync.presetName === curPreset && pendingMirrorSync.characterId === curChar);
                if (isSameRevPending && sameQueueScope && pendingMirrorSync) {
                    pendingMirrorSync = {
                        ...pendingMirrorSync,
                        mirror: mergeSameRevPendingScopeMirror(pendingMirrorSync.mirror, patch, pendingMatches, controllerContextEpoch, curScope, { isRawSnapshot: isRaw }),
                        contextEpoch: controllerContextEpoch,
                    };
                    consumeGranularPendingScopes(pendingScopeHydration, pendingMatches);
                    return;
                }
                const nextChatDataRev = isSameRevPending ? effectiveBaseRev : readChatDataRevision(patch, dataRevision);
                pendingMirrorSync = {
                    mirror: safeMirror, reset: Boolean(authorizedReset || (sameQueueScope && pendingMirrorSync?.reset)), contextEpoch: controllerContextEpoch,
                    chatKey: curChatKey, presetName: curPreset, characterId: curChar, chatDataRevision: nextChatDataRev, queuedSeq: ++preHandshakeQueueSeq,
                    ...(typeof dataRevision === 'number' ? { dataRevision } : {}),
                };
                if (nextChatDataRev > 0 || authorizedReset) chatSwitchResetArmed = false;
                consumeGranularPendingScopes(pendingScopeHydration, pendingMatches);
                return;
            }
            if (!scriptMetaOnly) {
                const nextChatDataRev = isSameRevPending ? effectiveBaseRev : readChatDataRevision(patch, dataRevision);
                if (authorizedReset) { committedChatDataRevision = nextChatDataRev; chatSwitchResetArmed = false; }
                else if (nextChatDataRev > committedChatDataRevision) { committedChatDataRevision = nextChatDataRev; chatSwitchResetArmed = false; }
                consumeGranularPendingScopes(pendingScopeHydration, pendingMatches);
            }
            postToSandbox({
                type: 'mirror_sync', transportSeq: ++mirrorTransportSeq, contextEpoch: controllerContextEpoch, mirror: safeMirror,
                ...(authorizedReset ? { reset: true } : {}),
                ...(!scriptMetaOnly && typeof dataRevision === 'number' ? { dataRevision } : {}),
            });
        },
        /** @param {string} eventType @param {unknown[]} args */
        emitEvent(eventType, args = []) { postToSandbox({ type: 'event', eventType, args }); },
        dispose() {
            if (!disposed) {
                disposed = true; lifecycle.markDisposed();
                controllerContextEpoch += 1; snapshotTransportSeq += 1; committedChatDataRevision = 0; chatSwitchResetArmed = false;
                pendingScopeHydration.presetVars = false; pendingScopeHydration.characterVars = false; pendingScopeHydration.charBooks = false;
                pendingIdentitySync = false; pendingChatSwitchReset = false; pendingMirrorSync = null; pendingScriptMetaSync = null;
            }
            if (teardown.isCompleted() && !bannerEl && !lifecycle.hasPendingRevoke()) return;
            /** @type {unknown[]} */ const disposeErrors = [];
            try {
                try { runRuntimeResourceTeardown(); } catch (err) {
                    if (err instanceof AggregateError) disposeErrors.push(...err.errors); else disposeErrors.push(err);
                }
                if (bannerEl) {
                    try { bannerEl.remove(); bannerEl = null; } catch (err) { reportError('removeBanner', err); disposeErrors.push(err); }
                }
                throwTeardownErrors(disposeErrors, 'TauriTavern: TavernHelper sandbox teardown failed');
            } finally {
                void lifecycle.retryPendingRevokes();
            }
        },
    };
}
