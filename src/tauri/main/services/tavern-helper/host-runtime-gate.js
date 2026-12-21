// @ts-check

import { sanitizeEventArg } from './scoped-script-utils.js';

/**
 * Strict three-state result for the native ScopedScriptRuntime vs third-party
 * `JS-Slash-Runner` mutual-exclusion gate.
 *
 * Fail-closed invariant: only `'native'` authorizes starting the native runtime.
 * Both `'delegated'` and `'unknown'` MUST prevent starting (and tear down any
 * running instance).
 *
 * @typedef {'native' | 'delegated' | 'unknown'} ScopedScriptRuntimeGateState
 */

export const SCOPED_SCRIPT_RUNTIME_GATE_STATE = Object.freeze({
    NATIVE: /** @type {'native'} */ ('native'),
    DELEGATED: /** @type {'delegated'} */ ('delegated'),
    UNKNOWN: /** @type {'unknown'} */ ('unknown'),
});

const DEFAULT_MAX_UNKNOWN_RETRIES = 6;
const DEFAULT_RETRY_DELAY_MS = 250;

/** @typedef {(options?: { resetRetries?: boolean }) => Promise<void> | void} ScopedScriptRuntimeReconciler */
/** @type {Set<ScopedScriptRuntimeReconciler>} */
const registeredReconcilers = new Set();

/**
 * Registers a host runtime reconciler so extension activation barriers can await teardown.
 * @param {ScopedScriptRuntimeReconciler} reconcileFn
 * @returns {() => void}
 */
export function registerScopedScriptRuntimeReconciler(reconcileFn) {
    if (typeof reconcileFn !== 'function') return () => {};
    registeredReconcilers.add(reconcileFn);
    return () => { registeredReconcilers.delete(reconcileFn); };
}

/**
 * Awaits all registered host runtime reconcilers so native ScopedScriptRuntime
 * finishes teardown before third-party extensions (e.g. `JS-Slash-Runner`) execute.
 * Fail-closed: propagates any reconciler/teardown failure so third-party activation aborts.
 * @param {{ resetRetries?: boolean }} [options]
 * @returns {Promise<void>}
 */
export async function awaitScopedScriptRuntimeReconcile(options = { resetRetries: true }) {
    const snapshot = Array.from(registeredReconcilers);
    if (snapshot.length === 0) return;
    await Promise.all(snapshot.map((fn) => Promise.resolve().then(() => fn(options))));
}

/**
 * Builds the canonical 16 SillyTavern event names forwarded into the native TavernHelper sandbox bus.
 * @param {Record<string, string>} eventTypes
 * @returns {string[]}
 */
export function getForwardedTavernEvents(eventTypes) {
    return [
        eventTypes.MESSAGE_RECEIVED, eventTypes.MESSAGE_SENT, eventTypes.MESSAGE_EDITED, eventTypes.MESSAGE_DELETED,
        eventTypes.MESSAGE_SWIPED, eventTypes.MESSAGE_UPDATED, eventTypes.CHAT_CHANGED, eventTypes.GENERATION_STARTED,
        eventTypes.GENERATION_AFTER_COMMANDS, eventTypes.GENERATION_STOPPED, eventTypes.GENERATION_ENDED,
        eventTypes.CHARACTER_EDITED, eventTypes.CHARACTER_DELETED, eventTypes.OAI_PRESET_CHANGED_AFTER,
        eventTypes.WORLDINFO_UPDATED, eventTypes.WORLDINFO_SETTINGS_UPDATED,
    ].filter(/** @returns {evt is string} */ (evt) => typeof evt === 'string' && evt.length > 0);
}

/**
 * @typedef {{
 *   findExtension?: (name: string) => { name: string; enabled: boolean } | null;
 *   extensionNames?: unknown;
 *   extension_settings?: { disabledExtensions?: unknown } | null;
 *   isOfflineExtensionsDiscoveryReady?: () => boolean;
 * }} ExtensionsGateModule
 */

/**
 * Resolves the mutual-exclusion gate state using fail-closed semantics:
 * `'delegated'` (runner enabled), `'native'` (discovery & settings ready, runner disabled), or `'unknown'`.
 * @param {{ loadExtensions?: () => Promise<ExtensionsGateModule | null | undefined>; onError?: (error: unknown) => void }} [options]
 * @returns {Promise<ScopedScriptRuntimeGateState>}
 */
export async function resolveScopedScriptRuntimeGateState({
    loadExtensions = () => import('../../../../scripts/extensions.js'),
    onError = (error) => { console.warn('TauriTavern: Failed to inspect JS-Slash-Runner extension state:', error); },
} = {}) {
    try {
        const extensions = await loadExtensions();
        if (!extensions || typeof extensions !== 'object' || typeof extensions.findExtension !== 'function') {
            return SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN;
        }
        const runner = extensions.findExtension('JS-Slash-Runner');
        if (runner != null && (typeof runner !== 'object' || typeof runner.enabled !== 'boolean')) {
            return SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN;
        }
        if (runner?.enabled === true) return SCOPED_SCRIPT_RUNTIME_GATE_STATE.DELEGATED;
        const hasValidSettings = Boolean(
            extensions.extension_settings && typeof extensions.extension_settings === 'object'
            && Array.isArray(extensions.extension_settings.disabledExtensions),
        );
        if (!hasValidSettings) return SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN;
        const hasExtensionNames = Array.isArray(extensions.extensionNames);
        if (typeof extensions.isOfflineExtensionsDiscoveryReady === 'function') {
            return extensions.isOfflineExtensionsDiscoveryReady() === true && hasExtensionNames
                ? SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE : SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN;
        }
        if (!hasExtensionNames || /** @type {unknown[]} */ (extensions.extensionNames).length === 0) {
            return SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN;
        }
        return SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE;
    } catch (error) {
        try { onError?.(error); } catch { /* Never allow diagnostics to break fail-closed gate resolution. */ }
        return SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN;
    }
}

/** @param {unknown} gateState @returns {boolean} */
export function isNativeScopedScriptRuntimeAllowed(gateState) {
    return gateState === SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE;
}

/**
 * Compatibility helper checking whether `JS-Slash-Runner` is confirmed enabled.
 * @param {{ loadExtensions?: () => Promise<ExtensionsGateModule | null | undefined>; onError?: (error: unknown) => void }} [options]
 * @returns {Promise<boolean>}
 */
export async function isScopedScriptRuntimeDelegatedToThirdParty(options = {}) {
    return (await resolveScopedScriptRuntimeGateState(options)) === SCOPED_SCRIPT_RUNTIME_GATE_STATE.DELEGATED;
}

/**
 * Attaches the 16 forwarded ST event listeners to `eventSource` and returns a disposer.
 * @param {{ eventSource: { on: (evt: string, fn: (...args: unknown[]) => void) => void; removeListener?: (evt: string, fn: (...args: unknown[]) => void) => void }; eventTypes: Record<string, string>; emitEvent: (evt: string, ...args: unknown[]) => void }} params
 * @returns {() => void}
 */
export function attachForwardedTavernEvents({ eventSource, eventTypes, emitEvent }) {
    const events = getForwardedTavernEvents(eventTypes);
    /** @type {Array<{ evt: string; handler: (...args: unknown[]) => void }>} */
    const attached = [];
    for (const evt of events) {
        /** @param {...unknown} args */
        const handler = (...args) => { emitEvent(evt, ...args.map((arg) => sanitizeEventArg(arg))); };
        eventSource.on(evt, handler);
        attached.push({ evt, handler });
    }
    return () => {
        /** @type {unknown[]} */
        const errors = [];
        /** @type {Array<{ evt: string; handler: (...args: unknown[]) => void }>} */
        const remaining = [];
        for (const entry of attached) {
            try { eventSource.removeListener?.(entry.evt, entry.handler); }
            catch (error) { errors.push(error); remaining.push(entry); }
        }
        attached.length = 0;
        attached.push(...remaining);
        if (errors.length === 1) throw errors[0];
        if (errors.length > 1) throw new AggregateError(errors, 'TauriTavern: Failed to detach forwarded Tavern events');
    };
}

/** @param {Record<string, string>} eventTypes @returns {string[]} */
function getRuntimeGateLifecycleEvents(eventTypes) {
    const raw = [eventTypes.EXTENSION_SETTINGS_LOADED, eventTypes.EXTENSIONS_FIRST_LOAD, eventTypes.SETTINGS_LOADED_AFTER, eventTypes.SETTINGS_UPDATED];
    /** @type {string[]} */
    const unique = [];
    for (const evt of raw) {
        if (typeof evt === 'string' && evt.length > 0 && !unique.includes(evt)) unique.push(evt);
    }
    return unique;
}

/**
 * Fail-closed lifecycle controller managing native TavernHelper host runtime
 * startup, bounded `'unknown'` retries, re-entrancy serialization, and awaited
 * teardown whenever `JS-Slash-Runner` becomes enabled or gate inspection fails.
 *
 * @param {{
 *   eventSource: {
 *     on: (evt: string, fn: (...args: unknown[]) => void) => void;
 *     once?: (evt: string, fn: (...args: unknown[]) => void) => void;
 *     removeListener?: (evt: string, fn: (...args: unknown[]) => void) => void;
 *   };
 *   eventTypes: Record<string, string>;
 *   resolveGateState?: () => Promise<ScopedScriptRuntimeGateState>;
 *   mountNativeRuntime: () => { dispose: () => void | Promise<void> } | null | undefined;
 *   registerReconciler?: (reconcileFn: ScopedScriptRuntimeReconciler) => () => void;
 *   maxUnknownRetries?: number;
 *   retryDelayMs?: number;
 *   scheduleTimer?: (fn: () => void, ms: number) => unknown;
 *   cancelTimer?: (handle: unknown) => void;
 *   onError?: (error: unknown) => void;
 * }} options
 */
export function createTavernHelperHostRuntimeController({
    eventSource,
    eventTypes,
    resolveGateState = () => resolveScopedScriptRuntimeGateState(),
    mountNativeRuntime,
    registerReconciler = registerScopedScriptRuntimeReconciler,
    maxUnknownRetries = DEFAULT_MAX_UNKNOWN_RETRIES,
    retryDelayMs = DEFAULT_RETRY_DELAY_MS,
    scheduleTimer = (fn, ms) => globalThis.setTimeout(fn, ms),
    cancelTimer = (handle) => {
        globalThis.clearTimeout(/** @type {ReturnType<typeof setTimeout>} */ (handle));
    },
    onError = (error) => {
        console.warn('TauriTavern: TavernHelper host runtime gate controller error:', error);
    },
}) {
    const retryLimit = Number.isInteger(maxUnknownRetries) && maxUnknownRetries >= 0 ? maxUnknownRetries : DEFAULT_MAX_UNKNOWN_RETRIES;
    const delayMs = typeof retryDelayMs === 'number' && Number.isFinite(retryDelayMs) && retryDelayMs >= 0 ? retryDelayMs : DEFAULT_RETRY_DELAY_MS;
    const lifecycleEvents = getRuntimeGateLifecycleEvents(eventTypes);
    const appReadyEvent = typeof eventTypes.APP_READY === 'string' && eventTypes.APP_READY.length > 0 ? eventTypes.APP_READY : '';

    let installed = false, started = false, disposed = false, listenersAttached = false, appReadyAttached = false;
    /** @type {ScopedScriptRuntimeGateState} */
    let gateState = SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN;
    /** @type {{ dispose: () => void | Promise<void> } | null} */
    let activeMount = null;
    let reconciling = false, reconcileQueued = false, unknownRetryCount = 0;
    /** @type {Promise<void> | null} */
    let currentReconcilePromise = null;
    /** @type {Promise<void> | null} */
    let activeTeardownPromise = null;
    /** @type {{ dispose: () => void | Promise<void> } | null} */
    let activeTeardownTarget = null;
    /** @type {(() => void) | null} */
    let unregisterReconcilerFn = null;
    /** @type {unknown} */
    let retryTimer = null;

    /** @param {unknown} error */
    function safeOnError(error) {
        try { onError?.(error); } catch { /* Swallow observer errors to guarantee zero unhandled rejections. */ }
    }

    function clearRetryTimer() {
        if (retryTimer === null) return;
        const handle = retryTimer;
        retryTimer = null;
        try { cancelTimer(handle); } catch (error) { safeOnError(error); }
    }

    /** @returns {Promise<void>} */
    function teardownActiveMount() {
        const current = activeMount;
        if (!current) return activeTeardownPromise ?? Promise.resolve();
        if (activeTeardownPromise && activeTeardownTarget === current) return activeTeardownPromise;

        const finishSuccess = () => {
            if (activeMount === current) activeMount = null;
        };

        const runDispose = () => {
            let res;
            try {
                res = current.dispose();
            } catch (error) {
                safeOnError(error);
                return { failed: true, error, pending: /** @type {Promise<void> | null} */ (null) };
            }
            if (res && typeof (/** @type {{ then?: unknown }} */ (res)).then === 'function') {
                const pending = Promise.resolve(res).then(
                    () => { finishSuccess(); },
                    (error) => { safeOnError(error); throw error; },
                );
                return { failed: false, error: undefined, pending };
            }
            finishSuccess();
            return { failed: false, error: undefined, pending: /** @type {Promise<void> | null} */ (null) };
        };

        if (!activeTeardownPromise) {
            const { failed, error, pending } = runDispose();
            if (failed) return Promise.reject(error);
            if (!pending) return Promise.resolve();
            activeTeardownTarget = current;
            /** @type {Promise<void>} */
            const tracked = pending.finally(() => {
                if (activeTeardownPromise === tracked) {
                    activeTeardownPromise = null;
                    activeTeardownTarget = null;
                }
            });
            activeTeardownPromise = tracked;
            return tracked;
        }

        const prev = activeTeardownPromise;
        activeTeardownTarget = current;
        /** @type {Promise<void>} */
        const tracked = prev.then(() => {
            const { failed, error, pending } = runDispose();
            if (failed) throw error;
            return pending ?? undefined;
        }).finally(() => {
            if (activeTeardownPromise === tracked) {
                activeTeardownPromise = null;
                activeTeardownTarget = null;
            }
        });
        activeTeardownPromise = tracked;
        return tracked;
    }

    /** @returns {Promise<void>} */
    function finishDisposedTeardown() {
        const pending = teardownActiveMount();
        if (!activeMount && !activeTeardownPromise) {
            unregisterReconciler();
            return pending;
        }
        return pending.then(() => {
            if (!activeMount) unregisterReconciler();
        });
    }

    function ensureReconcilerRegistered() {
        if (disposed || unregisterReconcilerFn || typeof registerReconciler !== 'function') return;
        try {
            const unreg = registerReconciler((opts) => {
                if (disposed) return finishDisposedTeardown();
                if (!started && !activeMount) return Promise.resolve();
                return reconcile(opts);
            });
            unregisterReconcilerFn = typeof unreg === 'function' ? unreg : null;
        } catch (error) {
            safeOnError(error);
        }
    }

    function unregisterReconciler() {
        const unreg = unregisterReconcilerFn;
        if (!unreg) return;
        unregisterReconcilerFn = null;
        try { unreg(); } catch (error) { safeOnError(error); }
    }

    function scheduleUnknownRetry() {
        if (disposed || !started || retryTimer !== null || unknownRetryCount >= retryLimit) return;
        unknownRetryCount += 1;
        try {
            retryTimer = scheduleTimer(() => {
                retryTimer = null;
                if (!disposed && started) void reconcile({ resetRetries: false }).catch(() => {});
            }, delayMs);
        } catch (error) {
            retryTimer = null;
            safeOnError(error);
        }
    }

    /**
     * Evaluates the gate and reconciles native runtime mount state, awaiting teardown before resolving.
     * Re-entrant calls coalesce cleanly so newer triggers are never lost.
     * @param {{ resetRetries?: boolean }} [opts]
     * @returns {Promise<void>}
     */
    function reconcile({ resetRetries = false } = {}) {
        if (disposed) return finishDisposedTeardown();
        if (resetRetries) { unknownRetryCount = 0; clearRetryTimer(); }
        if (reconciling && currentReconcilePromise) {
            reconcileQueued = true;
            return currentReconcilePromise;
        }
        reconciling = true;
        const loop = (async () => {
            let failed = false;
            try {
                do {
                    reconcileQueued = false;
                    clearRetryTimer();
                    if (disposed) break;

                    /** @type {ScopedScriptRuntimeGateState} */
                    let nextState = SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN;
                    try {
                        const resolved = await resolveGateState();
                        nextState = resolved === SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE || resolved === SCOPED_SCRIPT_RUNTIME_GATE_STATE.DELEGATED
                            ? resolved : SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN;
                    } catch (error) {
                        safeOnError(error);
                        nextState = SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN;
                    }

                    if (disposed) break;
                    gateState = nextState;

                    if (isNativeScopedScriptRuntimeAllowed(nextState)) {
                        if (activeTeardownPromise) { await activeTeardownPromise; if (disposed) break; }
                        // A newer lifecycle event arrived while awaiting gate/teardown; re-evaluate before mounting.
                        if (reconcileQueued) continue;
                        unknownRetryCount = 0;
                        if (!activeMount) {
                            try { activeMount = mountNativeRuntime() ?? null; }
                            catch (error) { activeMount = null; safeOnError(error); }
                        }
                    } else {
                        await teardownActiveMount();
                        if (disposed) break;
                        if (nextState === SCOPED_SCRIPT_RUNTIME_GATE_STATE.DELEGATED) unknownRetryCount = 0;
                        else if (!reconcileQueued && started && unknownRetryCount < retryLimit) scheduleUnknownRetry();
                    }
                } while (reconcileQueued && !disposed);
            } catch (error) {
                failed = true;
                throw error;
            } finally {
                try {
                    if (disposed && !failed) {
                        clearRetryTimer();
                        await teardownActiveMount();
                    }
                } finally {
                    reconciling = false;
                    currentReconcilePromise = null;
                }
            }
        })();
        currentReconcilePromise = loop;
        return loop;
    }

    const onLifecycleEvent = () => { if (!disposed && started) void reconcile({ resetRetries: true }).catch(() => {}); };

    function attachLifecycleListeners() {
        if (listenersAttached || disposed) return;
        listenersAttached = true;
        for (const evt of lifecycleEvents) eventSource.on(evt, onLifecycleEvent);
    }

    function detachLifecycleListeners() {
        if (!listenersAttached) return;
        listenersAttached = false;
        for (const evt of lifecycleEvents) eventSource.removeListener?.(evt, onLifecycleEvent);
    }

    /** @returns {Promise<void>} */
    function start() {
        if (disposed) return finishDisposedTeardown();
        if (started) return currentReconcilePromise ?? Promise.resolve();
        started = true;
        ensureReconcilerRegistered();
        attachLifecycleListeners();
        return reconcile({ resetRetries: true });
    }

    const onAppReady = () => {
        if (appReadyAttached && appReadyEvent) {
            appReadyAttached = false;
            eventSource.removeListener?.(appReadyEvent, onAppReady);
        }
        void start().catch(() => {});
    };

    function install() {
        if (disposed || installed) return;
        installed = true;
        ensureReconcilerRegistered();
        if (appReadyEvent) {
            appReadyAttached = true;
            if (typeof eventSource.once === 'function') eventSource.once(appReadyEvent, onAppReady);
            else eventSource.on(appReadyEvent, onAppReady);
        } else {
            void start().catch(() => {});
        }
    }

    /** @returns {Promise<void>} */
    function dispose() {
        if (!disposed) {
            disposed = true;
            reconcileQueued = false;
            if (appReadyAttached && appReadyEvent) {
                appReadyAttached = false;
                eventSource.removeListener?.(appReadyEvent, onAppReady);
            }
            detachLifecycleListeners();
            clearRetryTimer();
        }
        return finishDisposedTeardown();
    }

    return {
        install, start, reconcile, dispose,
        getState: () => gateState,
        isMounted: () => activeMount !== null,
        getUnknownRetryCount: () => unknownRetryCount,
    };
}
