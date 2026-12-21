// @ts-check

import { invoke } from '../../../tauri-bridge.js';
import { commandErrorStatus, extractErrorText } from '../../util/command-error-utils.js';
import { personaProjection, personaRecords } from '../../../tauri/main/kernel/persona-projection.js';
import { commitSettingsSnapshot } from '../../../tauri/main/services/settings/settings-commit.js';

/** @type {unknown} */
let settingsRevision = null;
/** @type {Record<string, any>} */
let personaBaseline = {};
/** @type {Array<{ previous: { hash_algorithm: string; settings_hash: string }; current: { hash_algorithm: string; settings_hash: string }; nextGlobals: Record<string, any> | null }>} */
let pendingNativeTransitions = [];
/** @type {Record<string, any> | null} */
let lastCommittedGlobalVariables = null;
/** @type {{ hash_algorithm: string; settings_hash: string } | null} */
let lastUnresolvedConflictExpectedRevision = null;

const MAX_PENDING_NATIVE_TRANSITIONS = 32;

function invalidateHostSettingsCache() {
    if (typeof window === 'undefined') {
        return;
    }
    window.__TAURITAVERN__?.invoke?.invalidateAll?.('get_sillytavern_settings');
}

/** @param {unknown} value */
function isPlainObject(value) {
    return Boolean(value && typeof value === 'object' && !Array.isArray(value));
}

/** @param {unknown} value */
function cloneGlobalVariablesMap(value) {
    if (!isPlainObject(value)) {
        return {};
    }
    return JSON.parse(JSON.stringify(value));
}

export class SettingsConflictError extends Error {
    /**
     * @param {string} message
     * @param {{ supersededByNativeWrite?: boolean }} [options]
     */
    constructor(message, options = {}) {
        super(message);
        this.name = 'SettingsConflictError';
        this.supersededByNativeWrite = Boolean(options.supersededByNativeWrite);
    }
}

/** @param {unknown} error */
export function isSettingsConflictError(error) {
    return error instanceof SettingsConflictError;
}

/** @param {unknown} revision */
function requireSettingsRevision(revision) {
    if (revision == null) throw new Error('Settings response missing revision');
    return revision;
}

/**
 * Only Persona cards have independent acknowledgements. The settings tree stays live
 * in its existing owners; no second settings tree is retained for change detection.
 * @param {any} settings
 * @param {unknown} revision
 */
export function captureSettingsSaveState(settings, revision) {
    settingsRevision = requireSettingsRevision(revision);
    personaBaseline = structuredClone(personaRecords(settings));
    pendingNativeTransitions = [];
    lastUnresolvedConflictExpectedRevision = null;
    lastCommittedGlobalVariables = cloneGlobalVariablesMap(settings?.extension_settings?.variables?.global);
}

/** @param {any} left @param {any} right */
function sameJsonValue(left, right) {
    return Object.is(left, right) || JSON.stringify(left) === JSON.stringify(right);
}

/**
 * @param {unknown} value
 * @returns {value is { hash_algorithm: string; settings_hash: string }}
 */
function isSettingsRevision(value) {
    return Boolean(
        value
        && typeof value === 'object'
        && typeof (/** @type {any} */ (value)).hash_algorithm === 'string'
        && typeof (/** @type {any} */ (value)).settings_hash === 'string',
    );
}

/** @param {unknown} left @param {unknown} right */
function sameSettingsRevision(left, right) {
    return isSettingsRevision(left)
        && isSettingsRevision(right)
        && left.hash_algorithm === right.hash_algorithm
        && left.settings_hash === right.settings_hash;
}

/**
 * Returns a snapshot of the latest confirmed/committed persisted global variables,
 * or `null` before settings have been loaded. Never exposes speculative in-flight
 * JS saves that may still fail with 409.
 * @returns {Record<string, any> | null}
 */
export function getCommittedSettingsGlobalVariables() {
    return lastCommittedGlobalVariables
        ? cloneGlobalVariablesMap(lastCommittedGlobalVariables)
        : null;
}

/**
 * Recursive 3-way merge for nested plain-object trees (matching Rust dot-path Patch semantics).
 * Concurrent edits to disjoint nested keys (e.g. `hero.hp` vs `hero.mp`) are both preserved;
 * primitives and arrays merge atomically at leaf granularity.
 * @param {any} base
 * @param {any} live
 * @param {any} next
 * @returns {{ value: any; hasLocalDivergence: boolean }}
 */
export function mergeGlobalVariablesThreeWay(base, live, next) {
    if (sameJsonValue(live, base)) {
        return { value: structuredClone(next), hasLocalDivergence: false };
    }
    if (sameJsonValue(next, base)) {
        return { value: structuredClone(live), hasLocalDivergence: !sameJsonValue(live, next) };
    }
    if (sameJsonValue(live, next)) {
        return { value: structuredClone(live), hasLocalDivergence: false };
    }
    if (isPlainObject(live) && isPlainObject(next)) {
        const baseObj = isPlainObject(base) ? base : {};
        /** @type {Record<string, any>} */
        const merged = {};
        let hasLocalDivergence = false;
        const keys = new Set([
            ...Object.keys(baseObj),
            ...Object.keys(live),
            ...Object.keys(next),
        ]);
        for (const key of keys) {
            const inBase = Object.prototype.hasOwnProperty.call(baseObj, key);
            const inLive = Object.prototype.hasOwnProperty.call(live, key);
            const inNext = Object.prototype.hasOwnProperty.call(next, key);
            const baseVal = inBase ? baseObj[key] : undefined;
            const liveVal = inLive ? live[key] : undefined;
            const nextVal = inNext ? next[key] : undefined;

            const liveChanged = inLive !== inBase || (inLive && !sameJsonValue(liveVal, baseVal));
            const nextChanged = inNext !== inBase || (inNext && !sameJsonValue(nextVal, baseVal));

            if (!liveChanged) {
                if (inNext) {
                    merged[key] = structuredClone(nextVal);
                }
            } else if (!nextChanged) {
                if (inLive) {
                    merged[key] = structuredClone(liveVal);
                }
                if (inLive !== inNext || (inLive && !sameJsonValue(liveVal, nextVal))) {
                    hasLocalDivergence = true;
                }
            } else if (inLive && inNext && isPlainObject(liveVal) && isPlainObject(nextVal)) {
                const child = mergeGlobalVariablesThreeWay(inBase ? baseVal : {}, liveVal, nextVal);
                merged[key] = child.value;
                if (child.hasLocalDivergence) {
                    hasLocalDivergence = true;
                }
            } else {
                if (inLive) {
                    merged[key] = structuredClone(liveVal);
                }
                if (inLive !== inNext || (inLive && !sameJsonValue(liveVal, nextVal))) {
                    hasLocalDivergence = true;
                }
            }
        }
        return { value: merged, hasLocalDivergence };
    }
    return { value: structuredClone(live), hasLocalDivergence: true };
}

/**
 * Consume any buffered out-of-order native transitions whose `previous` matches the current
 * `settingsRevision`, advancing along the contiguous revision chain without masking external
 * conflicts (which break the chain and therefore never match).
 * @returns {{ advanced: boolean; latestGlobals: Record<string, any> | null }}
 */
function drainPendingNativeTransitions() {
    if (settingsRevision == null || pendingNativeTransitions.length === 0) {
        return { advanced: false, latestGlobals: null };
    }
    let advanced = false;
    /** @type {Record<string, any> | null} */
    let latestGlobals = null;
    let progressed = true;
    while (progressed) {
        progressed = false;
        const matchIdx = pendingNativeTransitions.findIndex(
            item => sameSettingsRevision(settingsRevision, item.previous),
        );
        if (matchIdx >= 0) {
            const [matched] = pendingNativeTransitions.splice(matchIdx, 1);
            if (!matched) {
                break;
            }
            settingsRevision = {
                hash_algorithm: matched.current.hash_algorithm,
                settings_hash: matched.current.settings_hash,
            };
            if (matched.nextGlobals) {
                latestGlobals = cloneGlobalVariablesMap(matched.nextGlobals);
            }
            advanced = true;
            progressed = true;
        }
    }
    return { advanced, latestGlobals };
}

/**
 * Advance the cached settings revision after an in-process native Rust global-variable write.
 * Uses strict compare-and-swap (`settingsRevision === transition.previous`) with an ordered
 * pending-transition buffer so out-of-order responses (`B -> C` before `A -> B`, whether `A -> B`
 * is a JS settings save or an earlier native write) converge atomically to the latest state `C`
 * without resurrecting stale values or masking external 409 conflicts.
 * @param {{ previous?: unknown; current?: unknown } | null | undefined} transition
 * @param {Record<string, any> | null | undefined} [reconciledGlobals]
 * @returns {{ applied: boolean; previousCommittedGlobals: Record<string, any> | null; authoritativeGlobals: Record<string, any> | null; resolvedPriorConflict: boolean }}
 */
export function advanceSettingsRevisionAfterNativeGlobalWrite(transition, reconciledGlobals = null) {
    if (!transition || typeof transition !== 'object') {
        return { applied: false, previousCommittedGlobals: null, authoritativeGlobals: null, resolvedPriorConflict: false };
    }
    const { previous, current } = transition;
    if (!isSettingsRevision(previous) || !isSettingsRevision(current)) {
        return { applied: false, previousCommittedGlobals: null, authoritativeGlobals: null, resolvedPriorConflict: false };
    }
    const nextGlobals = isPlainObject(reconciledGlobals)
        ? cloneGlobalVariablesMap(reconciledGlobals)
        : null;
    if (sameSettingsRevision(previous, current)) {
        const matched = settingsRevision != null && sameSettingsRevision(settingsRevision, previous);
        if (!matched) {
            return { applied: false, previousCommittedGlobals: null, authoritativeGlobals: null, resolvedPriorConflict: false };
        }
        const previousCommittedGlobals = lastCommittedGlobalVariables
            ? cloneGlobalVariablesMap(lastCommittedGlobalVariables)
            : null;
        if (nextGlobals) {
            lastCommittedGlobalVariables = cloneGlobalVariablesMap(nextGlobals);
        }
        return {
            applied: true,
            previousCommittedGlobals,
            authoritativeGlobals: nextGlobals ? cloneGlobalVariablesMap(nextGlobals) : null,
            resolvedPriorConflict: false,
        };
    }
    if (settingsRevision != null && sameSettingsRevision(settingsRevision, previous)) {
        const previousCommittedGlobals = lastCommittedGlobalVariables
            ? cloneGlobalVariablesMap(lastCommittedGlobalVariables)
            : null;
        const resolvedPriorConflict = Boolean(
            lastUnresolvedConflictExpectedRevision
            && sameSettingsRevision(lastUnresolvedConflictExpectedRevision, previous),
        );
        if (resolvedPriorConflict) {
            lastUnresolvedConflictExpectedRevision = null;
        }
        settingsRevision = {
            hash_algorithm: current.hash_algorithm,
            settings_hash: current.settings_hash,
        };
        invalidateHostSettingsCache();
        const drained = drainPendingNativeTransitions();
        const authoritativeGlobals = drained.latestGlobals
            ? cloneGlobalVariablesMap(drained.latestGlobals)
            : nextGlobals;
        if (authoritativeGlobals) {
            lastCommittedGlobalVariables = cloneGlobalVariablesMap(authoritativeGlobals);
        }
        return {
            applied: true,
            previousCommittedGlobals,
            authoritativeGlobals: authoritativeGlobals ? cloneGlobalVariablesMap(authoritativeGlobals) : null,
            resolvedPriorConflict,
        };
    }
    if (settingsRevision == null) {
        return { applied: false, previousCommittedGlobals: null, authoritativeGlobals: null, resolvedPriorConflict: false };
    }
    const existing = pendingNativeTransitions.find(
        item => sameSettingsRevision(item.previous, previous) && sameSettingsRevision(item.current, current),
    );
    if (existing) {
        if (nextGlobals) {
            existing.nextGlobals = nextGlobals;
        }
    } else {
        pendingNativeTransitions.push({
            previous: {
                hash_algorithm: previous.hash_algorithm,
                settings_hash: previous.settings_hash,
            },
            current: {
                hash_algorithm: current.hash_algorithm,
                settings_hash: current.settings_hash,
            },
            nextGlobals,
        });
        if (pendingNativeTransitions.length > MAX_PENDING_NATIVE_TRANSITIONS) {
            pendingNativeTransitions.shift();
        }
    }
    return { applied: false, previousCommittedGlobals: null, authoritativeGlobals: null, resolvedPriorConflict: false };
}

/**
 * Refresh the disk projection without discarding edits waiting for the settings debounce.
 * @param {any} powerUser
 * @param {Record<string, any>} snapshot
 */
export function applyPersonaSnapshot(powerUser, snapshot) {
    if (settingsRevision == null) {
        throw new Error('Cannot refresh personas before settings have loaded');
    }
    const base = personaBaseline;
    const current = personaRecords({ power_user: powerUser });
    for (const id of new Set([...Object.keys(base), ...Object.keys(snapshot)])) {
        if (sameJsonValue(current[id], base[id])) {
            if (snapshot[id]) current[id] = structuredClone(snapshot[id]);
            else delete current[id];
        }
    }
    Object.assign(powerUser, personaProjection(current));
    personaBaseline = structuredClone(snapshot);
}

/** @param {any} powerUser */
export async function loadPersonaSnapshot(powerUser) {
    const snapshot = await invoke('get_personas');
    applyPersonaSnapshot(powerUser, snapshot);
    return Object.keys(snapshot);
}

/**
 * Capture the entire request before the first await. Only changed Persona cards
 * are projected into this request; omitting a card never deletes it.
 * @param {any} payload
 * @param {HeadersInit} [_headers]
 * @param {{ onDrainedGlobalVariables?: (previousCommittedGlobals: Record<string, any>, authoritativeGlobals: Record<string, any>) => void }} [options]
 */
export async function saveSettingsSnapshot(payload, _headers, options = {}) {
    if (settingsRevision == null) {
        throw new Error('Cannot save settings before settings have loaded');
    }
    let personaUpdates = Object.fromEntries(Object.entries(personaRecords(payload))
        .filter(([id, value]) => !sameJsonValue(personaBaseline[id], value)));
    // The small independent card snapshot must survive edits during the request.
    personaUpdates = JSON.parse(JSON.stringify(personaUpdates));
    payload = {
        ...payload,
        power_user: { ...payload.power_user, ...personaProjection(personaUpdates) },
    };
    const body = JSON.stringify(payload);
    if (typeof body !== 'string') throw new Error('Settings payload is not JSON serializable');

    const requestExpectedRevision = settingsRevision;
    const submittedGlobals = cloneGlobalVariablesMap(payload?.extension_settings?.variables?.global);

    let result;
    try {
        result = await commitSettingsSnapshot(invoke, body, requestExpectedRevision);
    } catch (error) {
        const message = extractErrorText(error).trim() || 'Settings save failed';
        if (commandErrorStatus(error) === 409) {
            invalidateHostSettingsCache();
            const supersededByNativeWrite = Boolean(
                isSettingsRevision(requestExpectedRevision)
                && isSettingsRevision(settingsRevision)
                && !sameSettingsRevision(settingsRevision, requestExpectedRevision),
            );
            if (!supersededByNativeWrite && isSettingsRevision(requestExpectedRevision)) {
                lastUnresolvedConflictExpectedRevision = {
                    hash_algorithm: requestExpectedRevision.hash_algorithm,
                    settings_hash: requestExpectedRevision.settings_hash,
                };
            }
            throw new SettingsConflictError(message, { supersededByNativeWrite });
        }
        throw new Error(message, { cause: error });
    }
    lastUnresolvedConflictExpectedRevision = null;
    settingsRevision = requireSettingsRevision(result.tauritavern_settings_revision);
    const drained = drainPendingNativeTransitions();
    lastCommittedGlobalVariables = drained.latestGlobals
        ? cloneGlobalVariablesMap(drained.latestGlobals)
        : submittedGlobals;
    const drainedGlobalVariables = drained.advanced && drained.latestGlobals
        ? {
            previousCommittedGlobals: cloneGlobalVariablesMap(submittedGlobals),
            authoritativeGlobals: cloneGlobalVariablesMap(drained.latestGlobals),
        }
        : null;
    // Apply drained native global updates in the SAME synchronous turn as advancing
    // `settingsRevision` so a subsequent native write cannot interleave between revision
    // advancement and live memory reconciliation.
    if (drainedGlobalVariables && typeof options?.onDrainedGlobalVariables === 'function') {
        options.onDrainedGlobalVariables(
            cloneGlobalVariablesMap(drainedGlobalVariables.previousCommittedGlobals),
            cloneGlobalVariablesMap(drainedGlobalVariables.authoritativeGlobals),
        );
    }
    const personaErrors = result.persona_errors ?? {};
    // Refreshes may arrive in flight. Advance only the cards this request saved.
    for (const [id, persona] of Object.entries(personaUpdates)) {
        if (!Object.hasOwn(personaErrors, id)) personaBaseline[id] = persona;
    }
    return { personaErrors, drainedGlobalVariables };
}

if (typeof globalThis === 'object' && globalThis !== null) {
    /** @type {any} */ (globalThis).__tauritavernSettingsPersistence = {
        ...(/** @type {any} */ (globalThis).__tauritavernSettingsPersistence || {}),
        advanceSettingsRevisionAfterNativeGlobalWrite,
    };
}
