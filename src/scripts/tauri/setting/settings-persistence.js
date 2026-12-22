// @ts-check

import { invoke } from '../../../tauri-bridge.js';
import { commandErrorStatus, extractErrorText } from '../../util/command-error-utils.js';
import { personaProjection, personaRecords } from '../../../tauri/main/kernel/persona-projection.js';
import { commitSettingsSnapshot } from '../../../tauri/main/services/settings/settings-commit.js';
import {
    SETTINGS_SECTION_KEYS,
    diffDirtySections,
    partitionSettingsIntoSections,
    serializeSettingsSections,
} from './settings-sections.js';
import {
    cancelPendingGlobalVariablesSaves,
    createDebouncedGlobalVariablesPersister,
    flushGlobalVariables,
    patchGlobalVariablesDelta,
    persistGlobalVariablesSnapshot,
    registerGlobalVariablesCanceller,
    registerGlobalVariablesFlusher,
} from './global-variables-persistence.js';

export {
    cancelPendingGlobalVariablesSaves,
    createDebouncedGlobalVariablesPersister,
    flushGlobalVariables,
    patchGlobalVariablesDelta,
    persistGlobalVariablesSnapshot,
    registerGlobalVariablesCanceller,
    registerGlobalVariablesFlusher,
};

/** @typedef {{ hash_algorithm: string; settings_hash: string; section_hashes?: Record<string, string> }} SettingsRevisionShape */
/** @typedef {{ onDrainedGlobalVariables?: (prev: Record<string, any>, next: Record<string, any>) => void; sectionHint?: string | Iterable<string> | null; forceFullCommit?: boolean }} SaveSettingsOptions */

/** @type {unknown} */
let settingsRevision = null;
/** @type {Record<string, string> | null} */
let sectionHashes = null;
/** @type {Record<string, string> | null} */
let sectionBaselineSerialized = null;
/** @type {Record<string, any>} */
let personaBaseline = {};
/** @type {Array<{ previous: SettingsRevisionShape; current: SettingsRevisionShape; nextGlobals: Record<string, any> | null }>} */
let pendingNativeTransitions = [];
/** @type {Record<string, any> | null} */
let lastCommittedGlobalVariables = null;
/** @type {SettingsRevisionShape | null} */
let lastUnresolvedConflictExpectedRevision = null;

const MAX_PENDING_NATIVE_TRANSITIONS = 32;

function invalidateHostSettingsCache() {
    if (typeof window !== 'undefined') window.__TAURITAVERN__?.invoke?.invalidateAll?.('get_sillytavern_settings');
}

/** @param {unknown} value @returns {value is Record<string, any>} */
function isPlainObject(value) {
    return Boolean(value && typeof value === 'object' && !Array.isArray(value));
}

/** @param {unknown} value */
function cloneGlobalVariablesMap(value) {
    return isPlainObject(value) ? JSON.parse(JSON.stringify(value)) : {};
}

/** @param {unknown} revision @returns {Record<string, string> | null} */
function extractSectionHashes(revision) {
    if (!isPlainObject(revision) || !isPlainObject(revision.section_hashes)) return null;
    /** @type {Record<string, string>} */
    const out = {};
    for (const key of SETTINGS_SECTION_KEYS) {
        const value = revision.section_hashes[key];
        if (typeof value === 'string' && value.trim().length > 0) out[key] = value;
    }
    return Object.keys(out).length > 0 ? out : null;
}

/** @param {unknown} error */
function isUnsupportedSectionCommitError(error) {
    return commandErrorStatus(error) !== 409
        && /commit_settings_sections/i.test(extractErrorText(error))
        && /(unexpected ipc command|not found|unknown command|not supported|not implemented)/i.test(extractErrorText(error));
}

export class SettingsConflictError extends Error {
    /** @param {string} message @param {{ supersededByNativeWrite?: boolean }} [options] */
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

/** @param {any} settings @param {unknown} revision */
export function captureSettingsSaveState(settings, revision) {
    settingsRevision = requireSettingsRevision(revision);
    sectionHashes = extractSectionHashes(revision);
    sectionBaselineSerialized = serializeSettingsSections(partitionSettingsIntoSections(settings));
    personaBaseline = structuredClone(personaRecords(settings));
    pendingNativeTransitions = [];
    lastUnresolvedConflictExpectedRevision = null;
    lastCommittedGlobalVariables = cloneGlobalVariablesMap(settings?.extension_settings?.variables?.global);
}

/** @param {any} left @param {any} right */
function sameJsonValue(left, right) {
    return Object.is(left, right) || JSON.stringify(left) === JSON.stringify(right);
}

/** @param {unknown} value @returns {value is SettingsRevisionShape} */
function isSettingsRevision(value) {
    return Boolean(
        value && typeof value === 'object'
        && typeof (/** @type {any} */ (value)).hash_algorithm === 'string'
        && typeof (/** @type {any} */ (value)).settings_hash === 'string',
    );
}

/** @param {unknown} left @param {unknown} right */
function sameSettingsRevision(left, right) {
    return isSettingsRevision(left) && isSettingsRevision(right)
        && left.hash_algorithm === right.hash_algorithm
        && left.settings_hash === right.settings_hash;
}

/**
 * Advances only the composite revision pointer from a native transition.
 * Never overwrites local `sectionHashes` with unverified remote section hashes, so
 * uncommitted sections retain the exact hash of the content loaded in this window.
 * @param {SettingsRevisionShape} next
 */
function applyRevisionFromTransition(next) {
    settingsRevision = {
        hash_algorithm: next.hash_algorithm,
        settings_hash: next.settings_hash,
        ...(sectionHashes ? { section_hashes: { ...sectionHashes } } : {}),
    };
}

/** @param {Record<string, any> | null | undefined} vars */
export function syncCommittedGlobalVariables(vars) {
    if (settingsRevision != null && isPlainObject(vars)) {
        lastCommittedGlobalVariables = cloneGlobalVariablesMap(vars);
    }
}

/** @returns {Record<string, any> | null} */
export function getCommittedSettingsGlobalVariables() {
    return lastCommittedGlobalVariables ? cloneGlobalVariablesMap(lastCommittedGlobalVariables) : null;
}

/**
 * Recursive 3-way merge for nested plain-object trees (matching Rust dot-path Patch semantics).
 * @param {any} base @param {any} live @param {any} next
 * @returns {{ value: any; hasLocalDivergence: boolean }}
 */
export function mergeGlobalVariablesThreeWay(base, live, next) {
    if (sameJsonValue(live, base)) return { value: structuredClone(next), hasLocalDivergence: false };
    if (sameJsonValue(next, base)) return { value: structuredClone(live), hasLocalDivergence: !sameJsonValue(live, next) };
    if (sameJsonValue(live, next)) return { value: structuredClone(live), hasLocalDivergence: false };
    if (!isPlainObject(live) || !isPlainObject(next)) return { value: structuredClone(live), hasLocalDivergence: true };

    const baseObj = isPlainObject(base) ? base : {};
    /** @type {Record<string, any>} */
    const merged = {};
    let hasLocalDivergence = false;
    for (const key of new Set([...Object.keys(baseObj), ...Object.keys(live), ...Object.keys(next)])) {
        const inBase = Object.hasOwn(baseObj, key);
        const inLive = Object.hasOwn(live, key);
        const inNext = Object.hasOwn(next, key);
        const liveChanged = inLive !== inBase || (inLive && !sameJsonValue(live[key], baseObj[key]));
        const nextChanged = inNext !== inBase || (inNext && !sameJsonValue(next[key], baseObj[key]));

        if (!liveChanged) {
            if (inNext) merged[key] = structuredClone(next[key]);
        } else if (nextChanged && inLive && inNext && isPlainObject(live[key]) && isPlainObject(next[key])) {
            const child = mergeGlobalVariablesThreeWay(inBase ? baseObj[key] : {}, live[key], next[key]);
            merged[key] = child.value;
            if (child.hasLocalDivergence) hasLocalDivergence = true;
        } else {
            if (inLive) merged[key] = structuredClone(live[key]);
            if (inLive !== inNext || (inLive && !sameJsonValue(live[key], next[key]))) hasLocalDivergence = true;
        }
    }
    return { value: merged, hasLocalDivergence };
}

/** @returns {{ advanced: boolean; latestGlobals: Record<string, any> | null }} */
function drainPendingNativeTransitions() {
    if (settingsRevision == null || pendingNativeTransitions.length === 0) {
        return { advanced: false, latestGlobals: null };
    }
    let advanced = false;
    /** @type {Record<string, any> | null} */
    let latestGlobals = null;
    while (true) {
        const matchIdx = pendingNativeTransitions.findIndex(item => sameSettingsRevision(settingsRevision, item.previous));
        if (matchIdx < 0) break;
        const [matched] = pendingNativeTransitions.splice(matchIdx, 1);
        if (!matched) break;
        applyRevisionFromTransition(matched.current);
        if (matched.nextGlobals) latestGlobals = cloneGlobalVariablesMap(matched.nextGlobals);
        advanced = true;
    }
    return { advanced, latestGlobals };
}

/**
 * Advance cached settings revision after an in-process native Rust settings or global-variable write.
 * @param {{ previous?: unknown; current?: unknown } | null | undefined} transition
 * @param {Record<string, any> | null | undefined} [reconciledGlobals]
 */
export function advanceSettingsRevisionAfterNativeGlobalWrite(transition, reconciledGlobals = null) {
    const empty = { applied: false, previousCommittedGlobals: null, authoritativeGlobals: null, resolvedPriorConflict: false };
    if (!transition || typeof transition !== 'object') return empty;
    const { previous, current } = transition;
    if (!isSettingsRevision(previous) || !isSettingsRevision(current)) return empty;

    const nextGlobals = isPlainObject(reconciledGlobals) ? cloneGlobalVariablesMap(reconciledGlobals) : null;
    if (sameSettingsRevision(previous, current)) {
        if (settingsRevision == null || !sameSettingsRevision(settingsRevision, previous)) return empty;
        const previousCommittedGlobals = lastCommittedGlobalVariables ? cloneGlobalVariablesMap(lastCommittedGlobalVariables) : null;
        if (nextGlobals) { lastCommittedGlobalVariables = cloneGlobalVariablesMap(nextGlobals); invalidateHostSettingsCache(); }
        return { applied: true, previousCommittedGlobals, authoritativeGlobals: nextGlobals ? cloneGlobalVariablesMap(nextGlobals) : null, resolvedPriorConflict: false };
    }
    if (settingsRevision != null && sameSettingsRevision(settingsRevision, previous)) {
        const previousCommittedGlobals = lastCommittedGlobalVariables ? cloneGlobalVariablesMap(lastCommittedGlobalVariables) : null;
        const resolvedPriorConflict = Boolean(lastUnresolvedConflictExpectedRevision && sameSettingsRevision(lastUnresolvedConflictExpectedRevision, previous));
        if (resolvedPriorConflict) lastUnresolvedConflictExpectedRevision = null;
        applyRevisionFromTransition(current);
        invalidateHostSettingsCache();
        const drained = drainPendingNativeTransitions();
        const authoritativeGlobals = drained.latestGlobals ? cloneGlobalVariablesMap(drained.latestGlobals) : nextGlobals;
        if (authoritativeGlobals) lastCommittedGlobalVariables = cloneGlobalVariablesMap(authoritativeGlobals);
        return { applied: true, previousCommittedGlobals, authoritativeGlobals: authoritativeGlobals ? cloneGlobalVariablesMap(authoritativeGlobals) : null, resolvedPriorConflict };
    }
    if (settingsRevision == null) return empty;

    const existing = pendingNativeTransitions.find(
        item => sameSettingsRevision(item.previous, previous) && sameSettingsRevision(item.current, current),
    );
    if (existing) {
        if (nextGlobals) existing.nextGlobals = nextGlobals;
    } else {
        const currentHashes = extractSectionHashes(current);
        pendingNativeTransitions.push({
            previous: { hash_algorithm: previous.hash_algorithm, settings_hash: previous.settings_hash },
            current: {
                hash_algorithm: current.hash_algorithm,
                settings_hash: current.settings_hash,
                ...(currentHashes ? { section_hashes: currentHashes } : {}),
            },
            nextGlobals,
        });
        if (pendingNativeTransitions.length > MAX_PENDING_NATIVE_TRANSITIONS) pendingNativeTransitions.shift();
    }
    return empty;
}

/**
 * Compatibility alias used by host bootstrap wiring when reconciling native writes.
 * @param {{ previous?: unknown; current?: unknown } | null | undefined} transition
 * @param {Record<string, any> | null | undefined} [reconciledGlobals]
 */
export function reconcileNativeSettingsWrite(transition, reconciledGlobals = null) {
    return advanceSettingsRevisionAfterNativeGlobalWrite(transition, reconciledGlobals);
}

/** @param {any} powerUser @param {Record<string, any>} snapshot */
export function applyPersonaSnapshot(powerUser, snapshot) {
    if (settingsRevision == null) throw new Error('Cannot refresh personas before settings have loaded');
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

/** @param {unknown} error @param {unknown} requestExpectedRevision */
function mapCommitError(error, requestExpectedRevision) {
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
        return new SettingsConflictError(message, { supersededByNativeWrite });
    }
    return new Error(message, { cause: error });
}

/**
 * Shared post-commit state reconciliation for both incremental section commits and legacy chunked commits.
 * Incremental commits advance `sectionHashes` and `sectionBaselineSerialized` strictly for
 * `committedSectionKeys` so concurrent edits in other windows are never silently masked.
 * @param {any} result @param {Record<string, any>} personaUpdates @param {Record<string, string>} nextSerialized
 * @param {string[] | null} committedSectionKeys @param {Record<string, any> | null} submittedGlobals @param {SaveSettingsOptions} options
 */
function finalizeSettingsCommit(result, personaUpdates, nextSerialized, committedSectionKeys, submittedGlobals, options) {
    lastUnresolvedConflictExpectedRevision = null;
    const returnedRevision = requireSettingsRevision(result.tauritavern_settings_revision);
    const returnedHashes = extractSectionHashes(returnedRevision);

    if (committedSectionKeys !== null) {
        const committedSet = new Set(committedSectionKeys);
        const previousHashes = sectionHashes;
        // Only advance composite `settingsRevision` when every uncommitted section has known,
        // non-empty, matching local and returned hashes. Otherwise a section missing a local
        // hash could silently adopt a newer composite revision and overwrite concurrent remote
        // edits if it later falls back to full-snapshot commit.
        const canAdvanceCompositeRevision = Boolean(
            returnedHashes
            && previousHashes
            && SETTINGS_SECTION_KEYS.every(
                key => committedSet.has(key)
                    || (
                        typeof previousHashes[key] === 'string'
                        && previousHashes[key].trim().length > 0
                        && typeof returnedHashes[key] === 'string'
                        && returnedHashes[key].trim().length > 0
                        && returnedHashes[key] === previousHashes[key]
                    ),
            ),
        );
        if (returnedHashes) {
            const mergedHashes = previousHashes ? { ...previousHashes } : {};
            for (const key of committedSectionKeys) {
                const updatedHash = returnedHashes[key];
                if (typeof updatedHash === 'string') mergedHashes[key] = updatedHash;
            }
            sectionHashes = Object.keys(mergedHashes).length > 0 ? mergedHashes : previousHashes;
        }
        if (canAdvanceCompositeRevision) {
            settingsRevision = isPlainObject(returnedRevision) && sectionHashes
                ? { ...returnedRevision, section_hashes: { ...sectionHashes } }
                : returnedRevision;
        }
        if (sectionBaselineSerialized) {
            for (const key of committedSectionKeys) {
                const val = nextSerialized[key];
                if (typeof val === 'string') sectionBaselineSerialized[key] = val;
            }
        }
    } else {
        settingsRevision = returnedRevision;
        if (returnedHashes) sectionHashes = { ...returnedHashes };
        sectionBaselineSerialized = { ...nextSerialized };
    }

    const drained = drainPendingNativeTransitions();
    const baseGlobals = submittedGlobals
        ? cloneGlobalVariablesMap(submittedGlobals)
        : (lastCommittedGlobalVariables ? cloneGlobalVariablesMap(lastCommittedGlobalVariables) : {});
    if (drained.latestGlobals) lastCommittedGlobalVariables = cloneGlobalVariablesMap(drained.latestGlobals);
    else if (submittedGlobals) lastCommittedGlobalVariables = cloneGlobalVariablesMap(submittedGlobals);
    const drainedGlobalVariables = drained.advanced && drained.latestGlobals
        ? { previousCommittedGlobals: baseGlobals, authoritativeGlobals: cloneGlobalVariablesMap(drained.latestGlobals) }
        : null;
    if (drainedGlobalVariables && typeof options?.onDrainedGlobalVariables === 'function') {
        options.onDrainedGlobalVariables(
            cloneGlobalVariablesMap(drainedGlobalVariables.previousCommittedGlobals),
            cloneGlobalVariablesMap(drainedGlobalVariables.authoritativeGlobals),
        );
    }
    const personaErrors = result.persona_errors ?? {};
    for (const [id, persona] of Object.entries(personaUpdates)) {
        if (!Object.hasOwn(personaErrors, id)) personaBaseline[id] = persona;
    }
    return { personaErrors, drainedGlobalVariables };
}

/**
 * Capture the request before the first await. Uses `commit_settings_sections` for dirty sections
 * when server `section_hashes` are known for every dirty section (0-IPC no-op when clean),
 * safely falling back to full `commitSettingsSnapshot` with complete `settingsRevision` CAS
 * whenever any dirty section lacks a known hash or the host does not support section commits.
 * @param {any} payload @param {HeadersInit} [_headers] @param {SaveSettingsOptions} [options]
 */
export async function saveSettingsSnapshot(payload, _headers, options = {}) {
    if (settingsRevision == null) throw new Error('Cannot save settings before settings have loaded');

    /** @type {Record<string, any>} */
    let personaUpdates = Object.fromEntries(
        Object.entries(personaRecords(payload)).filter(([id, value]) => !sameJsonValue(personaBaseline[id], value)),
    );
    personaUpdates = JSON.parse(JSON.stringify(personaUpdates));
    const hasPersonaUpdates = Object.keys(personaUpdates).length > 0;
    const requestExpectedRevision = settingsRevision;

    if (sectionHashes !== null && !options.forceFullCommit) {
        const partitioned = partitionSettingsIntoSections(payload);
        const { dirtySections, nextSerialized } = diffDirtySections(
            partitioned, sectionBaselineSerialized, options.sectionHint ?? null,
        );
        const dirtyKeys = Object.keys(dirtySections);
        if (dirtyKeys.length === 0 && !hasPersonaUpdates) {
            return { personaErrors: {}, drainedGlobalVariables: null };
        }
        /** @type {Record<string, string>} */
        const expectedSectionHashes = {};
        let hasAllExpectedHashes = true;
        for (const key of dirtyKeys) {
            const hash = sectionHashes[key];
            if (typeof hash !== 'string' || !hash.trim()) {
                hasAllExpectedHashes = false;
                break;
            }
            expectedSectionHashes[key] = hash;
        }
        if (hasAllExpectedHashes) {
            /** @type {Record<string, any>} */
            const request = { sections: dirtySections, expectedSectionHashes };
            if (hasPersonaUpdates) request.personaUpdates = personaUpdates;

            try {
                const result = await invoke('commit_settings_sections', { request });
                invalidateHostSettingsCache();
                return finalizeSettingsCommit(result, personaUpdates, nextSerialized, dirtyKeys, null, options);
            } catch (error) {
                if (!isUnsupportedSectionCommitError(error)) throw mapCommitError(error, requestExpectedRevision);
            }
        }
    }

    const fullPayload = { ...payload, power_user: { ...payload.power_user, ...personaProjection(personaUpdates) } };
    const body = JSON.stringify(fullPayload);
    if (typeof body !== 'string') throw new Error('Settings payload is not JSON serializable');
    const submittedGlobals = cloneGlobalVariablesMap(fullPayload?.extension_settings?.variables?.global);
    const fullSerialized = serializeSettingsSections(partitionSettingsIntoSections(fullPayload));

    let result;
    try {
        result = await commitSettingsSnapshot(invoke, body, requestExpectedRevision);
    } catch (error) {
        throw mapCommitError(error, requestExpectedRevision);
    }
    return finalizeSettingsCommit(result, personaUpdates, fullSerialized, null, submittedGlobals, options);
}

if (typeof globalThis === 'object' && globalThis !== null) {
    const existing = /** @type {any} */ (globalThis).__tauritavernSettingsPersistence || {};
    /** @type {any} */ (globalThis).__tauritavernSettingsPersistence = {
        ...existing,
        advanceSettingsRevisionAfterNativeGlobalWrite,
        reconcileNativeSettingsWrite: existing.reconcileNativeSettingsWrite ?? reconcileNativeSettingsWrite,
        flushGlobalVariables,
    };
}
