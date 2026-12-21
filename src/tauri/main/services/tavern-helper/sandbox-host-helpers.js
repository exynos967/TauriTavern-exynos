// @ts-check

import { TavernHelperSandboxViolationError, encodeScriptInstanceKey, validateMirrorIdentityAndEpoch } from './protocol.js';
import { stampMirrorEpoch } from './mirror-validation.js';

export const DEFAULT_MIN_HEIGHT_PX = 120;

const CONTEXT_BOUND_WRITE_METHODS = new Set([
    'rebindChatWorldbook', 'getOrCreateChatWorldbook', 'rebindCharWorldbooks',
    'setChatMessages', 'createChatMessages', 'deleteChatMessages',
    'replaceCharacter', 'replacePreset', 'replaceTavernRegexes',
    'saveChat', 'saveMetadata', 'triggerSlash',
]);

const VARIABLE_WRITE_METHODS = new Set([
    'replaceVariables', 'insertOrAssignVariables', 'insertVariables', 'deleteVariable',
]);

/** @param {string} method @param {Record<string, any>} params @returns {boolean} */
export function isContextBoundWriteRpc(method, params) {
    if (CONTEXT_BOUND_WRITE_METHODS.has(method)) return true;
    if (VARIABLE_WRITE_METHODS.has(method)) {
        const rawScope = String(params?.option?.scope ?? params?.option?.type ?? 'chat').trim().toLowerCase();
        return rawScope !== 'global' && rawScope !== 'script' && rawScope !== 'extension';
    }
    return false;
}

/** @param {TauriTavernHelperChatContext} liveCtx @returns {string | null} */
export function getOwnScriptScopeKey(liveCtx) {
    const ownKind = typeof liveCtx.scriptScopeKind === 'string' ? liveCtx.scriptScopeKind.trim() : '';
    const ownId = typeof liveCtx.scriptId === 'string' ? liveCtx.scriptId.trim() : '';
    if (!ownKind || !ownId) return null;
    const ownOwner = ownKind === 'global' ? '' : String(liveCtx.scriptOwnerId ?? '').trim();
    return `script:${encodeScriptInstanceKey(ownKind, ownOwner, ownId)}`;
}

/** @param {TauriTavernHelperChatContext} liveCtx @param {unknown} rawScope @param {unknown} rawScopeKey @returns {boolean} */
export function isForeignScriptScope(liveCtx, rawScope, rawScopeKey) {
    const scope = String(rawScope ?? '').trim().toLowerCase();
    const scopeKey = typeof rawScopeKey === 'string' ? rawScopeKey : '';
    if (scope !== 'script' && !scopeKey.startsWith('script:')) return false;
    const ownKey = getOwnScriptScopeKey(liveCtx);
    return !(ownKey && scopeKey === ownKey);
}

/**
 * Creates the sandboxed iframe element with strict referrer policy and sizing attributes.
 * @param {{ iframeClassName: string; sandboxAttr: string; headless: boolean; minHeight: number }} opts
 */
export function createSandboxIframe({ iframeClassName, sandboxAttr, headless, minHeight }) {
    const iframe = document.createElement('iframe');
    iframe.className = iframeClassName;
    iframe.referrerPolicy = 'no-referrer';
    iframe.setAttribute('sandbox', sandboxAttr);
    iframe.title = headless ? 'TavernHelper background script sandbox' : 'TavernHelper sandboxed card';
    if (headless) {
        iframe.style.cssText = 'position:absolute;width:0;height:0;border:0;opacity:0;pointer-events:none;';
        iframe.setAttribute('aria-hidden', 'true');
        iframe.tabIndex = -1;
    } else {
        iframe.style.cssText = `width:100%;border:0;height:${Math.max(DEFAULT_MIN_HEIGHT_PX, minHeight)}px;`;
    }
    return iframe;
}

/**
 * Ensures and updates the visible violation banner for non-headless sandbox frames.
 * @param {HTMLElement} container
 * @param {HTMLElement | null} existingBanner
 * @param {{ code: string; message: string }} violation
 * @returns {HTMLElement}
 */
export function renderViolationBanner(container, existingBanner, violation) {
    let bannerEl = existingBanner;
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
    return bannerEl;
}

/**
 * Captures the immutable script identity bound at sandbox mount time.
 * @param {Record<string, unknown>} scopeCtx
 * @param {Record<string, unknown> | null | undefined} initialMirror
 * @returns {Readonly<{ scriptScopeKind: string; scriptOwnerId: string; scriptId: string }>}
 */
export function captureBoundScriptIdentity(scopeCtx, initialMirror) {
    const sm = initialMirror && typeof initialMirror === 'object' && initialMirror.scriptMeta && typeof initialMirror.scriptMeta === 'object'
        ? /** @type {Record<string, unknown>} */ (initialMirror.scriptMeta) : {};
    const pick = (/** @type {unknown} */ a, /** @type {unknown} */ b) => (typeof a === 'string' && a.trim() ? a.trim() : (typeof b === 'string' && b.trim() ? b.trim() : ''));
    return Object.freeze({
        scriptScopeKind: pick(scopeCtx?.scriptScopeKind, sm.scriptScopeKind),
        scriptOwnerId: typeof scopeCtx?.scriptOwnerId === 'string' ? scopeCtx.scriptOwnerId.trim() : (typeof sm.scriptOwnerId === 'string' ? sm.scriptOwnerId.trim() : ''),
        scriptId: pick(scopeCtx?.scriptId, sm.scriptId),
    });
}

/**
 * Preserves immutable bound script identity fields on a context object when omitted.
 * @param {TauriTavernHelperChatContext} ctx
 * @param {Readonly<{ scriptScopeKind: string; scriptOwnerId: string; scriptId: string }>} bound
 * @returns {TauriTavernHelperChatContext}
 */
export function applyBoundScriptIdentity(ctx, bound) {
    /** @type {Record<string, any>} */ const out = { ...ctx };
    if (bound.scriptScopeKind && !out.scriptScopeKind) out.scriptScopeKind = bound.scriptScopeKind;
    if (bound.scriptScopeKind && out.scriptOwnerId === undefined) out.scriptOwnerId = bound.scriptOwnerId;
    if (bound.scriptId && !out.scriptId) out.scriptId = bound.scriptId;
    return /** @type {TauriTavernHelperChatContext} */ (out);
}

/**
 * Restamps a pre-handshake queued sync entry to `nextEpoch` on same-identity epoch advances.
 * @template {{ mirror: Record<string, unknown>; contextEpoch: number }} T
 * @param {T | null} entry
 * @param {number} nextEpoch
 * @returns {T | null}
 */
export function restampQueuedSyncEntry(entry, nextEpoch) {
    if (!entry) return null;
    return {
        ...entry,
        mirror: stampMirrorEpoch(entry.mirror, nextEpoch) || entry.mirror,
        contextEpoch: nextEpoch,
    };
}

/**
 * Consumes matched granular pending scope flags (`presetVars`, `characterVars`, `charBooks`).
 * @param {{ presetVars: boolean; characterVars: boolean; charBooks: boolean }} pending
 * @param {{ presetVars?: boolean; characterVars?: boolean; charBooks?: boolean }} matches
 */
export function consumeGranularPendingScopes(pending, matches) {
    if (matches.presetVars) pending.presetVars = false;
    if (matches.characterVars) pending.characterVars = false;
    if (matches.charBooks) pending.charBooks = false;
}

/**
 * Validates and orders pre-handshake queued data/scriptMeta entries for handshake flush.
 * @param {{ queuedMirror: any; queuedScriptMeta: any; liveScopeCtx: Record<string, unknown>; needIdentity: boolean; needChatReset: boolean; idSyncEpoch: number; controllerContextEpoch: number }} p
 */
export function selectHandshakeFlushQueue({ queuedMirror, queuedScriptMeta, liveScopeCtx, needIdentity, needChatReset, idSyncEpoch, controllerContextEpoch }) {
    const curChatKey = String(liveScopeCtx.chatKey ?? ''), curPreset = String(liveScopeCtx.presetName ?? ''), curChar = String(liveScopeCtx.characterId ?? '');
    const check = (/** @type {any} */ q) => Boolean(
        q && q.chatKey === curChatKey && q.presetName === curPreset && q.characterId === curChar
        && (needIdentity ? (q.contextEpoch >= idSyncEpoch && q.contextEpoch <= controllerContextEpoch) : q.contextEpoch <= controllerContextEpoch)
        && validateMirrorIdentityAndEpoch({ type: 'mirror_sync', contextEpoch: q.contextEpoch, mirror: q.mirror }, liveScopeCtx, needIdentity ? idSyncEpoch : q.contextEpoch).ok,
    );
    const validQueuedMirror = check(queuedMirror) ? queuedMirror : null;
    const validQueuedMeta = check(queuedScriptMeta) ? queuedScriptMeta : null;
    const flushList = /** @type {Array<{ kind: 'data' | 'meta'; queuedSeq: number }>} */ ([
        ...(validQueuedMirror ? [{ kind: /** @type {const} */ ('data'), queuedSeq: validQueuedMirror.queuedSeq }] : []),
        ...(validQueuedMeta ? [{ kind: /** @type {const} */ ('meta'), queuedSeq: validQueuedMeta.queuedSeq }] : []),
    ]).sort((a, b) => a.queuedSeq - b.queuedSeq);
    const snapshotNeedsReset = (needChatReset || Boolean(queuedMirror && queuedMirror.chatKey !== curChatKey)) && !validQueuedMirror;
    return { validQueuedMirror, validQueuedMeta, flushList, snapshotNeedsReset };
}

/**
 * Best-effort diagnostic logger that never throws even if console is overridden.
 * @param {string} context
 * @param {unknown} error
 */
export function safeReportSandboxError(context, error) {
    try {
        console.warn(`TauriTavern: TavernHelper sandbox host error (${context}):`, error);
    } catch {
        // Ignore logger failures so callers never raise secondary rejections.
    }
}

/**
 * Safely invokes a host callback (sync or async) without allowing thrown errors
 * or returned Promise rejections to escape as unhandled rejections.
 *
 * @param {string} label
 * @param {(() => unknown) | undefined} fn
 * @param {(context: string, error: unknown) => void} [reportError]
 */
export function safeInvokeHostCallback(label, fn, reportError = safeReportSandboxError) {
    if (typeof fn !== 'function') return;
    try {
        const result = fn();
        if (result && typeof (/** @type {{ then?: unknown }} */ (result)).then === 'function') {
            void Promise.resolve(result).catch((err) => {
                try { reportError(label, err); } catch { /* ignore */ }
            });
        }
    } catch (error) {
        try { reportError(label, error); } catch { /* ignore */ }
    }
}

/**
 * Posts a message to a sandbox `MessagePort` with full exception containment.
 * When posting an `ok: true` `rpc_res` fails (e.g. non-cloneable payload), falls
 * back to sending a guaranteed-cloneable error `rpc_res` so the caller never hangs.
 *
 * @param {MessagePort | null | undefined} port
 * @param {Record<string, unknown>} payload
 * @param {{ isDisposed?: () => boolean; reportError?: (context: string, error: unknown) => void }} [options]
 * @returns {boolean}
 */
export function safePostMessage(port, payload, { isDisposed, reportError = safeReportSandboxError } = {}) {
    if (!port || isDisposed?.()) return false;
    try {
        port.postMessage(payload);
        return true;
    } catch (error) {
        try { reportError('postMessage', error); } catch { /* ignore */ }
        if (payload && payload.type === 'rpc_res' && payload.ok === true && typeof payload.id === 'number') {
            const errObj = error instanceof Error ? error : new Error(String(error));
            const rawCode = /** @type {{ code?: unknown }} */ (errObj).code;
            const fallbackPayload = {
                type: 'rpc_res',
                id: payload.id,
                ok: false,
                error: `Failed to serialize RPC response: ${errObj.message}`,
                errorName: typeof errObj.name === 'string' && errObj.name ? errObj.name : 'Error',
                errorCode: typeof rawCode === 'string' && rawCode ? rawCode : 'TAVERN_HELPER_POST_MESSAGE_FAILED',
            };
            try {
                if (!isDisposed?.()) {
                    port.postMessage(fallbackPayload);
                }
            } catch (fallbackError) {
                try { reportError('postMessage:fallback', fallbackError); } catch { /* ignore */ }
            }
        }
        return false;
    }
}

/**
 * Wraps dynamic port lookup behind `safePostMessage` so downstream RPC helpers
 * (e.g. stream token forwarding) inherit identical clone/port error containment.
 *
 * @param {() => MessagePort | null} getPort
 * @param {() => boolean} isDisposed
 * @param {(context: string, error: unknown) => void} [reportError]
 * @returns {MessagePort | null}
 */
export function getSafeHostPortFacade(getPort, isDisposed, reportError = safeReportSandboxError) {
    const port = getPort();
    if (!port || isDisposed()) return null;
    return /** @type {MessagePort} */ (/** @type {unknown} */ ({
        postMessage(/** @type {Record<string, unknown>} */ payload) {
            safePostMessage(getPort(), payload, { isDisposed, reportError });
        },
    }));
}

/**
 * Coordinates strict FIFO execution (`hostWriteQueue`) and independent FIFO
 * response delivery (`hostWriteResponseQueue`) for ordered sandbox write RPCs,
 * ensuring post-write context snapshots never block subsequent writes while
 * guaranteeing FIFO `rpc_res` delivery and zero unhandled rejections.
 *
 * @param {{
 *   postToSandbox: (payload: Record<string, unknown>) => boolean;
 *   surfaceViolation: (violation: { code: string; message: string; operation: string }) => void;
 *   isDisposed: () => boolean;
 *   reportError?: (context: string, error: unknown) => void;
 * }} deps
 */
export function createSandboxRpcScheduler({
    postToSandbox,
    surfaceViolation,
    isDisposed,
    reportError = safeReportSandboxError,
}) {
    /** Strict FIFO execution queue for ordered state mutations. */
    let hostWriteQueue = Promise.resolve();
    /** Independent FIFO response-delivery queue (never blocks hostWriteQueue). */
    let hostWriteResponseQueue = Promise.resolve();
    /** @param {string} ctx @param {unknown} err */
    const safeReport = (ctx, err) => {
        try { reportError(ctx, err); } catch { /* ignore */ }
    };

    /**
     * @param {{
     *   id: number;
     *   method: string;
     *   orderedWrite: boolean;
     *   runRpc: (deferPostWrite: (task: Promise<unknown>) => void) => Promise<unknown>;
     * }} req
     */
    function schedule({ id, method, orderedWrite, runRpc }) {
        /** @type {Promise<unknown>[]} */
        const postWriteTasks = [];
        /** @param {Promise<unknown>} task */
        const deferPostWrite = (task) => {
            postWriteTasks.push(Promise.resolve(task).catch((err) => {
                safeReport('postWriteTask', err);
            }));
        };
        const execute = () => runRpc(deferPostWrite);

        /** @param {{ ok: true; result: unknown } | { ok: false; error: unknown }} outcome */
        const deliverOutcome = (outcome) => {
            try {
                if (outcome.ok) {
                    postToSandbox({ type: 'rpc_res', id, ok: true, result: outcome.result });
                    return;
                }
                const errObj = outcome.error instanceof Error ? outcome.error : new Error(String(outcome.error));
                if (!isDisposed() && errObj instanceof TavernHelperSandboxViolationError) {
                    surfaceViolation({ code: errObj.code, message: errObj.message, operation: errObj.operation || method });
                }
                postToSandbox({
                    type: 'rpc_res',
                    id,
                    ok: false,
                    error: errObj.message,
                    errorName: errObj.name,
                    errorCode: /** @type {any} */ (errObj).code ?? '',
                });
            } catch (err) {
                safeReport('deliverRpcOutcome', err);
            }
        };

        /** @param {Promise<unknown>} executionPromise */
        const settleWithPostWrite = (executionPromise) => executionPromise.then(
            async (result) => {
                if (postWriteTasks.length > 0) await Promise.allSettled(postWriteTasks);
                return /** @type {{ ok: true; result: unknown }} */ ({ ok: true, result });
            },
            async (error) => {
                if (postWriteTasks.length > 0) await Promise.allSettled(postWriteTasks);
                return /** @type {{ ok: false; error: unknown }} */ ({ ok: false, error });
            },
        );

        if (orderedWrite) {
            const prevWrite = hostWriteQueue;
            const prevResponse = hostWriteResponseQueue;
            const execution = prevWrite.then(execute);
            hostWriteQueue = execution.then(() => {}, () => {});
            const settledOutcome = settleWithPostWrite(execution);
            hostWriteResponseQueue = Promise.all([prevResponse, settledOutcome])
                .then(([, outcome]) => { deliverOutcome(outcome); })
                .catch((err) => { safeReport('hostWriteResponseQueue', err); });
            return;
        }

        void settleWithPostWrite(Promise.resolve().then(execute))
            .then((outcome) => { deliverOutcome(outcome); })
            .catch((err) => { safeReport('rpc', err); });
    }

    return { schedule };
}

/**
 * Rethrows one teardown error verbatim or wraps multiple teardown errors in an `AggregateError`.
 *
 * @param {unknown[]} errors
 * @param {string} aggregateMessage
 */
export function throwTeardownErrors(errors, aggregateMessage) {
    if (errors.length === 1) throw errors[0];
    if (errors.length > 1) throw new AggregateError(errors, aggregateMessage);
}

/**
 * Tracks completed teardown step keys so partial failures can be retried
 * without duplicating already-succeeded cleanup work or reporting false success.
 *
 * @param {string} aggregateMessage
 * @param {(context: string, error: unknown) => void} [reportError]
 */
export function createRetryableTeardown(aggregateMessage, reportError) {
    /** @type {Set<string>} */
    const doneSteps = new Set();
    let completed = false;
    return {
        isCompleted: () => completed,
        /** @param {(runStep: (key: string, fn: () => void, errorContext?: string) => void, errors: unknown[]) => void} execute */
        run(execute) {
            if (completed) return;
            /** @type {unknown[]} */
            const errors = [];
            /** @param {string} key @param {() => void} fn @param {string} [errorContext] */
            const runStep = (key, fn, errorContext) => {
                if (doneSteps.has(key)) return;
                try {
                    fn();
                    doneSteps.add(key);
                } catch (err) {
                    if (errorContext && reportError) {
                        try { reportError(errorContext, err); } catch { /* ignore */ }
                    }
                    errors.push(err);
                }
            };
            execute(runStep, errors);
            throwTeardownErrors(errors, aggregateMessage);
            completed = true;
        },
    };
}
