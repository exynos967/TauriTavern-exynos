// @ts-check

import { sanitizeEventArg } from './scoped-script-utils.js';

/**
 * Builds the canonical SillyTavern event names forwarded into the native TavernHelper sandbox bus.
 * @param {Record<string, string>} eventTypes
 * @returns {string[]}
 */
export function getForwardedTavernEvents(eventTypes) {
    return [
        eventTypes.MESSAGE_RECEIVED,
        eventTypes.MESSAGE_SENT,
        eventTypes.MESSAGE_EDITED,
        eventTypes.MESSAGE_DELETED,
        eventTypes.MESSAGE_SWIPED,
        eventTypes.MESSAGE_UPDATED,
        eventTypes.CHAT_CHANGED,
        eventTypes.GENERATION_STARTED,
        eventTypes.GENERATION_AFTER_COMMANDS,
        eventTypes.GENERATION_STOPPED,
        eventTypes.GENERATION_ENDED,
        eventTypes.CHARACTER_EDITED,
        eventTypes.CHARACTER_DELETED,
        eventTypes.CHARACTER_MESSAGE_RENDERED,
        eventTypes.USER_MESSAGE_RENDERED,
        eventTypes.SETTINGS_UPDATED,
        eventTypes.PRESET_CHANGED,
        eventTypes.OAI_PRESET_CHANGED_AFTER,
        eventTypes.WORLDINFO_UPDATED,
        eventTypes.WORLDINFO_SETTINGS_UPDATED,
    ].filter(/** @returns {evt is string} */ (evt) => typeof evt === 'string' && evt.length > 0);
}

/**
 * Attaches the forwarded ST event listeners to `eventSource` and returns a retryable disposer.
 * @param {{
 *   eventSource: {
 *     on: (evt: string, fn: (...args: unknown[]) => void) => void;
 *     removeListener?: (evt: string, fn: (...args: unknown[]) => void) => void;
 *   };
 *   eventTypes: Record<string, string>;
 *   emitEvent: (evt: string, ...args: unknown[]) => void;
 * }} params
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

export const SCOPED_SCRIPT_RUNTIME_GATE_STATE = Object.freeze({
    NATIVE: 'native', DELEGATED: 'delegated', UNKNOWN: 'unknown',
});

/** @typedef {(options?: { resetRetries?: boolean }) => Promise<void> | void} Reconciler */
/** @type {Set<Reconciler>} */
const reconcilers = new Set();

/** @param {Reconciler} fn */
export function registerScopedScriptRuntimeReconciler(fn) {
    reconcilers.add(fn);
    return () => { reconcilers.delete(fn); };
}

/** Third-party activation must stop if native teardown fails. */
export async function awaitScopedScriptRuntimeReconcile(options = { resetRetries: true }) {
    await Promise.all(Array.from(reconcilers, fn => fn(options)));
}

const { NATIVE, DELEGATED, UNKNOWN } = SCOPED_SCRIPT_RUNTIME_GATE_STATE;

/** @param {{
 *   loadExtensions?: () => Promise<any>;
 *   loadSettingsSnapshot?: () => Promise<any>;
 * }} [options] */
export async function resolveScopedScriptRuntimeGateState({
    loadExtensions = () => import('../../../../scripts/extensions.js'),
    loadSettingsSnapshot = () => import('../../../../scripts/tauri/ipc/settings-ipc.js')
        .then(m => m.getSillyTavernSettingsSnapshot()),
} = {}) {
    const ext = await loadExtensions();
    if (ext.isScopedScriptRuntimeDelegatedToThirdParty()) return DELEGATED;
    if (ext.isOfflineExtensionsDiscoveryReady()
        && Array.isArray(ext.extension_settings?.disabledExtensions)
        && Array.isArray(ext.extensionNames)) {
        return NATIVE;
    }
    // Align with src/script.js: when extensions are disabled or first-boot settings are absent,
    // offline extension discovery never runs; resolve directly to NATIVE instead of stalling in UNKNOWN.
    try {
        const snapshot = await loadSettingsSnapshot();
        if (
            snapshot
            && (
                snapshot.enable_extensions === false
                || snapshot.result === 'file not find'
                || (Object.hasOwn(snapshot, 'settings') && !snapshot.settings)
            )
        ) {
            return NATIVE;
        }
    } catch {
        // Ignore when settings IPC is unavailable in isolated host environments.
    }
    return UNKNOWN;
}

/**
 * @param {{
 *   eventSource: { on: (evt: string, fn: () => void) => void; removeListener: (evt: string, fn: () => void) => void };
 *   eventTypes: Record<string, string>;
 *   mountNativeRuntime: () => { dispose: () => void };
 *   resolveGateState?: () => Promise<string>;
 *   registerReconciler?: typeof registerScopedScriptRuntimeReconciler;
 * }} options
 */
export function createTavernHelperHostRuntimeController({
    eventSource, eventTypes, mountNativeRuntime, resolveGateState = resolveScopedScriptRuntimeGateState,
    registerReconciler = registerScopedScriptRuntimeReconciler,
}) {
    const readyEvent = eventTypes.APP_READY;
    const events = [eventTypes.EXTENSION_SETTINGS_LOADED, eventTypes.EXTENSIONS_FIRST_LOAD,
        eventTypes.SETTINGS_LOADED_AFTER, eventTypes.SETTINGS_UPDATED].filter(evt => typeof evt === 'string');
    let started = false, disposed = false, generation = 0, retries = 0;
    /** @type {ReturnType<typeof setTimeout> | undefined} */
    let timer;
    /** @type {ReturnType<typeof mountNativeRuntime> | null} */
    let mount = null;
    /** @type {(() => void) | undefined} */
    let unregister;
    /** @type {string} */
    let state = UNKNOWN;
    /** @param {unknown} error */
    const report = error => console.warn('TauriTavern: scoped runtime gate failed:', error);

    let teardownPending = false;
    function unmount() {
        if (!mount) return;
        teardownPending = true;
        mount.dispose();
        mount = null;
        teardownPending = false;
    }

    /** @param {{resetRetries?: boolean}} [options] */
    async function reconcile({ resetRetries = true } = {}) {
        if (disposed) return dispose();
        if (!started) return;
        const request = ++generation;
        clearTimeout(timer);
        if (resetRetries) retries = 0;
        let next;
        try { next = await resolveGateState(); }
        catch (error) { report(error); next = UNKNOWN; }
        if (disposed) return;
        if (generation !== request) return pending;
        state = next === NATIVE || next === DELEGATED ? next : UNKNOWN;
        if (state === NATIVE) {
            if (teardownPending) unmount();
            mount ??= mountNativeRuntime();
        } else {
            unmount();
            if (state === UNKNOWN && retries++ < 6) {
                timer = setTimeout(() => { void schedule({ resetRetries: false }).catch(report); }, 250);
            }
        }
    }

    // All activation barriers wait for the newest discovery result.
    let pending = Promise.resolve();
    /** @param {{resetRetries?: boolean}} [options] @returns {Promise<void>} */
    function schedule(options) {
        pending = reconcile(options);
        return pending;
    }
    const onChange = () => { void schedule().catch(report); };
    function start() {
        if (disposed || started) return pending;
        started = true;
        if (readyEvent) eventSource.removeListener(readyEvent, onReady);
        for (const evt of events) eventSource.on(evt, onChange);
        return schedule();
    }
    const onReady = () => { void start().catch(report); };
    function install() {
        if (disposed || unregister) return;
        unregister = registerReconciler(schedule);
        if (readyEvent) eventSource.on(readyEvent, onReady);
        else onReady();
    }
    function dispose() {
        disposed = true;
        clearTimeout(timer);
        if (readyEvent) eventSource.removeListener(readyEvent, onReady);
        for (const evt of events) eventSource.removeListener(evt, onChange);
        unmount();
        unregister?.();
    }
    return { install, start, reconcile: schedule, dispose, getState: () => state, isMounted: () => mount !== null };
}
