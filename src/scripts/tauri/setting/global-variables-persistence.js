// @ts-check

import { invoke } from '../../../tauri-bridge.js';
import {
    advanceSettingsRevisionAfterNativeGlobalWrite,
    syncCommittedGlobalVariables,
} from './settings-persistence.js';

/**
 * @typedef {{
 *   getVariables: () => Record<string, any> | null | undefined;
 *   fallbackSave?: (() => void) | undefined;
 *   delayMs?: number | undefined;
 *   invokeTransport?: ((command: string, args?: any) => Promise<any>) | undefined;
 *   onReconciled?: ((variables: Record<string, any>) => void) | undefined;
 * }} GlobalVariablesPersisterConfig
 */

const DEFAULT_GLOBAL_VARS_DEBOUNCE_MS = 250;

/** @type {Set<() => Promise<void>>} */
const registeredFlushers = new Set();
/** @type {Set<() => void>} */
const registeredCancellers = new Set();

function invalidateHostSettingsCache() {
    if (typeof window !== 'undefined') {
        window.__TAURITAVERN__?.invoke?.invalidateAll?.('get_sillytavern_settings');
    }
}

/** @param {unknown} value @returns {value is Record<string, any>} */
function isPlainObject(value) {
    return Boolean(value && typeof value === 'object' && !Array.isArray(value));
}

/** @param {any} value */
function cloneJsonValue(value) {
    return value === undefined ? undefined : JSON.parse(JSON.stringify(value));
}

/** @param {unknown} value @returns {Record<string, any>} */
function cloneGlobalVariablesMap(value) {
    return isPlainObject(value) ? JSON.parse(JSON.stringify(value)) : {};
}

/** @param {any} left @param {any} right */
function sameJsonValue(left, right) {
    return Object.is(left, right) || JSON.stringify(left) === JSON.stringify(right);
}

/**
 * Defines or overwrites a literal own enumerable data property without triggering
 * `Object.prototype.__proto__` mutation for special keys like `"__proto__"`.
 * @param {Record<string, any>} target
 * @param {string} key
 * @param {any} value
 */
function setOwnDataProperty(target, key, value) {
    Object.defineProperty(target, key, {
        value,
        writable: true,
        enumerable: true,
        configurable: true,
    });
}

/** @param {unknown} response */
function extractTransition(response) {
    if (!isPlainObject(response)) return null;
    if (isPlainObject(response.transition)
        && isPlainObject(response.transition.previous)
        && isPlainObject(response.transition.current)) {
        return response.transition;
    }
    if (isPlainObject(response.previous) && isPlainObject(response.current)) {
        return { previous: response.previous, current: response.current };
    }
    return null;
}

/**
 * Reconciles authoritative server global variables into the live map using a top-level
 * 3-way merge against `preFlightLive`, preserving unsubmitted local edits and any
 * out-of-order native reconciliations that arrived while the patch was in flight.
 * @param {Record<string, any>} live
 * @param {Record<string, any>} preFlightLive
 * @param {Record<string, any>} authoritativeVars
 * @param {Map<string, any>} pendingSet
 * @param {Set<string>} pendingDelete
 */
function reconcileLiveGlobalsMap(live, preFlightLive, authoritativeVars, pendingSet, pendingDelete) {
    const allKeys = new Set([
        ...Object.keys(preFlightLive),
        ...Object.keys(live),
        ...Object.keys(authoritativeVars),
    ]);
    for (const key of allKeys) {
        if (pendingSet.has(key) || pendingDelete.has(key)) continue;
        const inBase = Object.hasOwn(preFlightLive, key);
        const inLive = Object.hasOwn(live, key);
        const inRemote = Object.hasOwn(authoritativeVars, key);
        const liveChangedDuringFlight = inLive !== inBase
            || (inLive && !sameJsonValue(live[key], preFlightLive[key]));
        const remoteChangedFromBase = inRemote !== inBase
            || (inRemote && !sameJsonValue(authoritativeVars[key], preFlightLive[key]));

        if (!liveChangedDuringFlight || remoteChangedFromBase) {
            if (inRemote) setOwnDataProperty(live, key, cloneJsonValue(authoritativeVars[key]));
            else if (inLive) delete live[key];
        }
    }
}

/**
 * Registers a global-variable flusher into the app-wide flush barrier.
 * @param {() => Promise<void>} flusher
 * @returns {() => void}
 */
export function registerGlobalVariablesFlusher(flusher) {
    registeredFlushers.add(flusher);
    return () => {
        registeredFlushers.delete(flusher);
    };
}

/**
 * Registers a global-variable canceller so post-sync reloads can discard stale unsaved timers/deltas.
 * @param {() => void} canceller
 * @returns {() => void}
 */
export function registerGlobalVariablesCanceller(canceller) {
    registeredCancellers.add(canceller);
    return () => {
        registeredCancellers.delete(canceller);
    };
}

/**
 * Cancels and resets every registered debounced global-variable persister.
 */
export function cancelPendingGlobalVariablesSaves() {
    for (const canceller of Array.from(registeredCancellers)) {
        canceller();
    }
}

/**
 * Drains every registered global-variable persister, rejecting if any flush fails.
 * @param {string} [_reason]
 */
export async function flushGlobalVariables(_reason = 'manual') {
    const flushers = Array.from(registeredFlushers);
    if (flushers.length === 0) return;
    /** @type {unknown[]} */
    const errors = [];
    for (const flusher of flushers) {
        try {
            await flusher();
        } catch (error) {
            errors.push(error);
        }
    }
    if (errors.length > 0) throw errors[0];
}

/**
 * Persists a full global variables snapshot via `chat_state_handle:set_global_variables`.
 * Kept for backwards compatibility; prefer `patchGlobalVariablesDelta` for incremental updates.
 * @param {Record<string, any> | null | undefined} variables
 * @param {(command: string, args?: any) => Promise<any>} [invokeTransport]
 */
export async function persistGlobalVariablesSnapshot(variables, invokeTransport = invoke) {
    const snapshot = cloneGlobalVariablesMap(variables);
    const transition = await invokeTransport('chat_state_handle', {
        request: { action: 'set_global_variables', variables: snapshot },
    });
    invalidateHostSettingsCache();
    if (transition && typeof transition === 'object') {
        const outcome = advanceSettingsRevisionAfterNativeGlobalWrite(transition, snapshot);
        if (!outcome.applied) syncCommittedGlobalVariables(snapshot);
    } else {
        syncCommittedGlobalVariables(snapshot);
    }
    return transition;
}

/**
 * Atomically patches literal top-level global-variable keys via
 * `chat_state_handle:patch_global_variables` without clobbering disjoint concurrent keys.
 * @param {{ set?: Record<string, any>; delete?: string[] }} delta
 * @param {(command: string, args?: any) => Promise<any>} [invokeTransport]
 */
export async function patchGlobalVariablesDelta(delta, invokeTransport = invoke) {
    const set = cloneGlobalVariablesMap(delta?.set);
    const deleteKeys = Array.isArray(delta?.delete) ? delta.delete.map(String) : [];
    const response = await invokeTransport('chat_state_handle', {
        request: {
            action: 'patch_global_variables',
            set,
            delete: deleteKeys,
        },
    });
    invalidateHostSettingsCache();
    const transition = extractTransition(response);
    const authoritativeVars = isPlainObject(response?.variables)
        ? cloneGlobalVariablesMap(response.variables)
        : null;
    if (transition) {
        const outcome = advanceSettingsRevisionAfterNativeGlobalWrite(transition, authoritativeVars);
        if (!outcome.applied && authoritativeVars) syncCommittedGlobalVariables(authoritativeVars);
    } else if (authoritativeVars) {
        syncCommittedGlobalVariables(authoritativeVars);
    }
    return { transition, variables: authoritativeVars };
}

/**
 * Debounced, key-level incremental global-variable persister with failure retention,
 * in-flight serialization, and 3-way server reconciliation.
 * @param {GlobalVariablesPersisterConfig} config
 */
export function createDebouncedGlobalVariablesPersister(config) {
    const delayMs = config.delayMs ?? DEFAULT_GLOBAL_VARS_DEBOUNCE_MS;
    /** @type {Map<string, any>} */
    const pendingSet = new Map();
    /** @type {Set<string>} */
    const pendingDelete = new Set();
    /** @type {Map<string, number>} */
    const keySeq = new Map();
    let nextSeq = 0;
    let resetEpoch = 0;
    /** @type {Record<string, any> | null} */
    let knownSnapshot = null;
    /** @type {ReturnType<typeof setTimeout> | null} */
    let timer = null;
    /** @type {Promise<void> | null} */
    let activeFlush = null;
    /** @type {unknown} */
    let lastError = null;

    const ensureKnownSnapshot = () => {
        if (knownSnapshot === null) {
            knownSnapshot = cloneGlobalVariablesMap(config.getVariables());
        }
        return knownSnapshot;
    };

    const usesExplicitNonTauriFallback = () => (
        typeof config.invokeTransport !== 'function'
        && typeof window === 'undefined'
        && typeof config.fallbackSave === 'function'
    );

    /** @param {string} key @param {any} value */
    const enqueueSet = (key, value) => {
        nextSeq += 1;
        keySeq.set(key, nextSeq);
        if (value === undefined) {
            pendingSet.delete(key);
            pendingDelete.add(key);
            if (knownSnapshot !== null) delete knownSnapshot[key];
        } else {
            const cloned = cloneJsonValue(value);
            pendingDelete.delete(key);
            pendingSet.set(key, cloned);
            if (knownSnapshot !== null) setOwnDataProperty(knownSnapshot, key, cloned);
        }
    };

    /** @param {string} key */
    const enqueueDelete = (key) => {
        nextSeq += 1;
        keySeq.set(key, nextSeq);
        pendingSet.delete(key);
        pendingDelete.add(key);
        if (knownSnapshot !== null) delete knownSnapshot[key];
    };

    const scheduleTimer = () => {
        if (usesExplicitNonTauriFallback()) {
            pendingSet.clear();
            pendingDelete.clear();
            config.fallbackSave?.();
            return;
        }
        if (timer !== null) clearTimeout(timer);
        timer = setTimeout(() => {
            timer = null;
            if (pendingSet.size === 0 && pendingDelete.size === 0) return;
            void startFlush().catch(err => {
                console.warn('TauriTavern: Failed to persist global variables:', err);
            });
        }, delayMs);
    };

    const runFlush = async () => {
        while (pendingSet.size > 0 || pendingDelete.size > 0) {
            if (usesExplicitNonTauriFallback()) {
                pendingSet.clear();
                pendingDelete.clear();
                config.fallbackSave?.();
                break;
            }

            /** @type {Array<[string, any]>} */
            const batchEntries = [];
            /** @type {Map<string, number>} */
            const batchSeq = new Map();
            for (const [k, v] of pendingSet.entries()) {
                batchEntries.push([k, v]);
                batchSeq.set(k, keySeq.get(k) ?? 0);
            }
            const batchSet = Object.fromEntries(batchEntries);
            /** @type {string[]} */
            const batchDelete = [];
            for (const k of pendingDelete.values()) {
                batchDelete.push(k);
                batchSeq.set(k, keySeq.get(k) ?? 0);
            }
            pendingSet.clear();
            pendingDelete.clear();

            const liveBefore = config.getVariables();
            const preFlightLive = cloneGlobalVariablesMap(liveBefore);
            const flushResetEpoch = resetEpoch;

            try {
                const { variables: authoritativeVars } = await patchGlobalVariablesDelta(
                    { set: batchSet, delete: batchDelete },
                    config.invokeTransport ?? invoke,
                );
                if (resetEpoch !== flushResetEpoch) {
                    return;
                }
                lastError = null;
                if (authoritativeVars) {
                    const liveNow = config.getVariables();
                    if (isPlainObject(liveNow)) {
                        reconcileLiveGlobalsMap(liveNow, preFlightLive, authoritativeVars, pendingSet, pendingDelete);
                        knownSnapshot = cloneGlobalVariablesMap(liveNow);
                    } else {
                        knownSnapshot = cloneGlobalVariablesMap(authoritativeVars);
                    }
                    config.onReconciled?.(cloneGlobalVariablesMap(authoritativeVars));
                }
            } catch (err) {
                if (resetEpoch !== flushResetEpoch) {
                    return;
                }
                for (const [k, v] of batchEntries) {
                    if (!pendingSet.has(k) && !pendingDelete.has(k) && (keySeq.get(k) ?? 0) === (batchSeq.get(k) ?? 0)) {
                        pendingSet.set(k, v);
                    }
                }
                for (const k of batchDelete) {
                    if (!pendingSet.has(k) && !pendingDelete.has(k) && (keySeq.get(k) ?? 0) === (batchSeq.get(k) ?? 0)) {
                        pendingDelete.add(k);
                    }
                }
                lastError = err;
                throw err;
            }
        }
    };

    const startFlush = () => {
        if (activeFlush) return activeFlush;
        const promise = runFlush().finally(() => {
            if (activeFlush === promise) activeFlush = null;
        });
        activeFlush = promise;
        return promise;
    };

    /** Legacy untargeted trigger: derives key-level delta against `knownSnapshot`. */
    const schedule = () => {
        if (usesExplicitNonTauriFallback()) {
            config.fallbackSave?.();
            return;
        }
        const baseline = ensureKnownSnapshot();
        const current = cloneGlobalVariablesMap(config.getVariables());
        for (const key of new Set([...Object.keys(baseline), ...Object.keys(current)])) {
            const inPrev = Object.hasOwn(baseline, key);
            const inCurr = Object.hasOwn(current, key);
            if (!inCurr && inPrev) {
                enqueueDelete(key);
            } else if (inCurr && (!inPrev || !sameJsonValue(baseline[key], current[key]))) {
                enqueueSet(key, current[key]);
            }
        }
        if (pendingSet.size > 0 || pendingDelete.size > 0) scheduleTimer();
    };

    /** @param {string} key @param {any} value */
    schedule.recordSet = (key, value) => {
        enqueueSet(key, value);
        scheduleTimer();
    };

    /** @param {string} key */
    schedule.recordDelete = (key) => {
        enqueueDelete(key);
        scheduleTimer();
    };

    schedule.flush = async () => {
        if (timer !== null) {
            clearTimeout(timer);
            timer = null;
        }
        while (activeFlush || pendingSet.size > 0 || pendingDelete.size > 0) {
            if (activeFlush) await activeFlush;
            if (pendingSet.size > 0 || pendingDelete.size > 0) await startFlush();
        }
    };

    schedule.cancel = () => {
        if (timer !== null) {
            clearTimeout(timer);
            timer = null;
        }
    };

    schedule.reset = () => {
        resetEpoch += 1;
        schedule.cancel();
        pendingSet.clear();
        pendingDelete.clear();
        keySeq.clear();
        knownSnapshot = null;
        lastError = null;
    };

    schedule.hasDirty = () => pendingSet.size > 0 || pendingDelete.size > 0;
    schedule.getLastError = () => lastError;

    return schedule;
}
