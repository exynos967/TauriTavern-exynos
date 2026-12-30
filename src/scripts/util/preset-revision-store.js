// @ts-check

import { deletePreset, savePreset } from '../tauri/ipc/settings-ipc.js';

/**
 * Authoritative client-side optimistic-locking revision tracking and save protocol
 * for presets across PresetManager and OpenAI chat-completion preset flows.
 */

/** @typedef {'unresolved' | 'reloaded' | 'cancelled'} PresetConflictResolution */
/** @typedef {'reload' | 'force' | 'cancel'} PresetConflictAction */

/**
 * Normalizes preset API identifiers to match Rust `PresetType::to_api_id()`.
 * @param {unknown} apiId
 * @returns {string}
 */
export function normalizePresetApiId(apiId) {
    return String(apiId ?? '').trim();
}

/**
 * @param {unknown} value
 * @returns {value is number}
 */
export function isValidPresetRevision(value) {
    return typeof value === 'number' && Number.isSafeInteger(value) && value >= 0;
}

/**
 * @param {unknown} value
 * @returns {value is Record<string, unknown>}
 */
function isPlainObject(value) {
    return Boolean(value && typeof value === 'object' && !Array.isArray(value));
}

export class PresetConflictError extends Error {
    /**
     * @param {string} message
     * @param {{ apiId: string; presetName: string; expectedRevision?: number | undefined; currentRevision?: number | undefined; resolution?: PresetConflictResolution }} details
     */
    constructor(message, details) {
        super(message || 'Preset revision conflict');
        this.name = 'PresetConflictError';
        this.status = 409;
        this.apiId = normalizePresetApiId(details.apiId);
        this.presetName = details.presetName;
        this.expectedRevision = details.expectedRevision;
        this.currentRevision = details.currentRevision;
        /** @type {PresetConflictResolution} */
        this.resolution = details.resolution ?? 'unresolved';
    }
}

/**
 * @param {unknown} error
 * @returns {error is PresetConflictError}
 */
export function isPresetConflictError(error) {
    return error instanceof PresetConflictError;
}

export class PresetRevisionStore {
    constructor() {
        /** @type {Map<string, Map<string, number>>} */
        this._revisions = new Map();
        /** @type {object | null} */
        this._lastCapturedSnapshot = null;
    }

    /**
     * Captures authoritative `preset_revisions` from a settings snapshot payload.
     * Passing the same object reference repeatedly within one load cycle is a cheap no-op.
     * Passing `undefined` or `null` preserves existing tracked baselines for legacy callers.
     * @param {unknown} presetRevisions
     */
    captureFromSettingsSnapshot(presetRevisions) {
        if (!isPlainObject(presetRevisions)) {
            return;
        }
        if (this._lastCapturedSnapshot === presetRevisions) {
            return;
        }
        this._lastCapturedSnapshot = presetRevisions;
        this._revisions.clear();
        for (const [rawApiId, bucket] of Object.entries(presetRevisions)) {
            const apiId = normalizePresetApiId(rawApiId);
            if (!apiId || !isPlainObject(bucket)) {
                continue;
            }
            let apiMap = this._revisions.get(apiId);
            if (!apiMap) {
                apiMap = new Map();
                this._revisions.set(apiId, apiMap);
            }
            for (const [presetName, revision] of Object.entries(bucket)) {
                if (presetName && isValidPresetRevision(revision)) {
                    apiMap.set(presetName, revision);
                }
            }
        }
    }

    /**
     * Synchronizes the tracked revision for a single `(apiId, name)` preset from a
     * settings snapshot's `preset_revisions` map without touching any
     * other preset's tracked baseline.
     *
     * If a valid revision exists for `(apiId, name)`, updates only that entry;
     * otherwise deletes only that single entry so stale baselines cannot linger.
     *
     * @param {string} apiId
     * @param {string} name
     * @param {unknown} presetRevisions
     * @returns {number | undefined}
     */
    captureSingleFromSettingsSnapshot(apiId, name, presetRevisions) {
        const canonicalApi = normalizePresetApiId(apiId);
        if (!canonicalApi || !name) {
            return undefined;
        }

        if (isPlainObject(presetRevisions)) {
            /** @type {unknown} */
            let bucket = presetRevisions[canonicalApi];
            if (!isPlainObject(bucket)) {
                for (const [rawApiId, candidate] of Object.entries(presetRevisions)) {
                    if (normalizePresetApiId(rawApiId) === canonicalApi && isPlainObject(candidate)) {
                        bucket = candidate;
                        break;
                    }
                }
            }

            const revision = isPlainObject(bucket) ? bucket[name] : undefined;
            if (isValidPresetRevision(revision)) {
                this.set(canonicalApi, name, revision);
                return revision;
            }
        }

        this.delete(canonicalApi, name);
        return undefined;
    }

    /**
     * @param {string} apiId
     * @param {string} name
     * @returns {number | undefined}
     */
    get(apiId, name) {
        const canonicalApi = normalizePresetApiId(apiId);
        if (!canonicalApi || !name) {
            return undefined;
        }
        return this._revisions.get(canonicalApi)?.get(name);
    }

    /**
     * @param {string} apiId
     * @param {string} name
     * @returns {boolean}
     */
    has(apiId, name) {
        return this.get(apiId, name) !== undefined;
    }

    /**
     * @param {string} apiId
     * @param {string} name
     * @param {unknown} revision
     */
    set(apiId, name, revision) {
        const canonicalApi = normalizePresetApiId(apiId);
        if (!canonicalApi || !name || !isValidPresetRevision(revision)) {
            return;
        }
        let apiMap = this._revisions.get(canonicalApi);
        if (!apiMap) {
            apiMap = new Map();
            this._revisions.set(canonicalApi, apiMap);
        }
        apiMap.set(name, revision);
    }

    /**
     * @param {string} apiId
     * @param {string} name
     */
    delete(apiId, name) {
        const canonicalApi = normalizePresetApiId(apiId);
        if (!canonicalApi || !name) {
            return;
        }
        const apiMap = this._revisions.get(canonicalApi);
        if (!apiMap) {
            return;
        }
        apiMap.delete(name);
        if (apiMap.size === 0) {
            this._revisions.delete(canonicalApi);
        }
    }

    clear() {
        this._revisions.clear();
        this._lastCapturedSnapshot = null;
    }

    /**
     * Computes the `expectedRevision` to send for a preset save:
     * - Explicit `force: true` omits `expectedRevision` (unconditional overwrite).
     * - Explicit numeric `explicitExpectedRevision` is honored verbatim.
     * - Known baseline revision in this store is always forwarded.
     * - Brand-new presets (`!existsLocally`) send `0` to prevent silent concurrent creation races.
     * - Existing presets loaded from legacy mocks without `preset_revisions` omit `expectedRevision`.
     * @param {string} apiId
     * @param {string} name
     * @param {{ existsLocally?: boolean; force?: boolean; explicitExpectedRevision?: number | undefined }} [options]
     * @returns {number | undefined}
     */
    resolveExpectedRevision(apiId, name, options = {}) {
        if (options.force === true) {
            return undefined;
        }
        if (isValidPresetRevision(options.explicitExpectedRevision)) {
            return options.explicitExpectedRevision;
        }
        const tracked = this.get(apiId, name);
        if (tracked !== undefined) {
            return tracked;
        }
        if (options.existsLocally === false) {
            return 0;
        }
        return undefined;
    }
}

export function createPresetRevisionStore() {
    return new PresetRevisionStore();
}

export const defaultPresetRevisionStore = new PresetRevisionStore();

/** @param {unknown} presetRevisions */
export function capturePresetRevisions(presetRevisions) {
    defaultPresetRevisionStore.captureFromSettingsSnapshot(presetRevisions);
}

/**
 * Updates only a single `(apiId, name)` preset's tracked revision from a settings snapshot
 * without clearing or mutating any other preset's revision baseline.
 * @param {string} apiId
 * @param {string} name
 * @param {unknown} presetRevisions
 * @returns {number | undefined}
 */
export function captureSinglePresetRevision(apiId, name, presetRevisions) {
    return defaultPresetRevisionStore.captureSingleFromSettingsSnapshot(apiId, name, presetRevisions);
}

/** @param {string} apiId @param {string} name */
export function getPresetRevision(apiId, name) {
    return defaultPresetRevisionStore.get(apiId, name);
}

/** @param {string} apiId @param {string} name @param {unknown} revision */
export function setPresetRevision(apiId, name, revision) {
    defaultPresetRevisionStore.set(apiId, name, revision);
}

/** @param {string} apiId @param {string} name */
export function deletePresetRevision(apiId, name) {
    defaultPresetRevisionStore.delete(apiId, name);
}

/**
 * Native and compatibility deletes must both leave a create-only baseline.
 * A late delete acknowledgement must not invalidate a subsequent recreation.
 * @param {{ apiId: string; name: string }} target
 * @param {Parameters<typeof deletePreset>[1]} [deps]
 */
export async function deleteStoredPreset({ apiId, name }, deps) {
    const before = getPresetRevision(apiId, name);
    const result = await deletePreset({ apiId, name }, deps);
    if (getPresetRevision(apiId, name) === before) {
        setPresetRevision(apiId, name, 0);
    }
    return result;
}

/**
 * @param {string} apiId
 * @param {string} name
 * @param {{ existsLocally?: boolean; force?: boolean; explicitExpectedRevision?: number | undefined }} [options]
 */
export function resolveExpectedPresetRevision(apiId, name, options = {}) {
    return defaultPresetRevisionStore.resolveExpectedRevision(apiId, name, options);
}

export function resetPresetRevisionsForTest() {
    defaultPresetRevisionStore.clear();
}

/**
 * Extracts a parsed preset document for `(apiId, name)` from a settings snapshot.
 * @param {unknown} snapshot
 * @param {string} apiId
 * @param {string} name
 * @returns {{ found: boolean; preset: Record<string, any> | null }}
 */
export function extractPresetFromSettingsSnapshot(snapshot, apiId, name) {
    if (!isPlainObject(snapshot) || !name) {
        return { found: false, preset: null };
    }
    const canonicalApi = normalizePresetApiId(apiId);
    /** @type {Record<string, [string, string]>} */
    const indexedApis = {
        openai: ['openai_setting_names', 'openai_settings'],
    };

    const indexedPair = indexedApis[canonicalApi];
    if (indexedPair) {
        const [namesKey, valuesKey] = indexedPair;
        const names = snapshot[namesKey];
        const values = snapshot[valuesKey];
        if (!Array.isArray(names) || !Array.isArray(values)) {
            return { found: false, preset: null };
        }
        const index = names.indexOf(name);
        if (index < 0 || index >= values.length) {
            return { found: false, preset: null };
        }
        const raw = values[index];
        if (typeof raw === 'string') {
            try {
                const parsed = JSON.parse(raw);
                return isPlainObject(parsed)
                    ? { found: true, preset: parsed }
                    : { found: false, preset: null };
            } catch {
                return { found: false, preset: null };
            }
        }
        return isPlainObject(raw)
            ? { found: true, preset: structuredClone(raw) }
            : { found: false, preset: null };
    }

    if (canonicalApi === 'reasoning') {
        const list = snapshot[canonicalApi];
        if (!Array.isArray(list)) {
            return { found: false, preset: null };
        }
        for (const item of list) {
            let parsed = item;
            if (typeof item === 'string') {
                try {
                    parsed = JSON.parse(item);
                } catch {
                    continue;
                }
            }
            if (isPlainObject(parsed) && parsed.name === name) {
                return { found: true, preset: structuredClone(parsed) };
            }
        }
    }

    return { found: false, preset: null };
}

/**
 * Extracts a human-readable message from an IPC save error without throwing.
 * @param {unknown} error
 * @returns {string}
 */
function readSaveErrorMessage(error) {
    if (error instanceof Error && error.message.trim()) {
        return error.message.trim();
    }
    if (typeof error === 'string' && error.trim()) {
        return error.trim();
    }
    if (isPlainObject(error)) {
        const candidate = error.error ?? error.message;
        if (typeof candidate === 'string' && candidate.trim()) {
            return candidate.trim();
        }
    }
    return 'Preset could not be saved';
}

/**
 * Executes a preset save through `settings-ipc.js` (`savePreset`) with optimistic locking:
 * - Attaches `expectedRevision` (or `force: true` when explicitly overwriting).
 * - Updates the revision baseline store with the server-returned `revision`.
 * - On HTTP 409 Conflict, never silently overwrites and never loops retries; delegates
 *   recovery choice (`reload`, single explicit `force`, or `cancel`) to `onConflict`.
 *
 * @param {{
 *   apiId: string;
 *   name: string;
 *   preset: unknown;
 *   existsLocally?: boolean;
 *   force?: boolean;
 *   expectedRevision?: number | undefined;
 *   allowConflictPrompt?: boolean;
 *   store?: PresetRevisionStore;
 *   savePresetFn?: typeof savePreset;
 *   onConflict?: (info: { apiId: string; name: string; expectedRevision: number | undefined; currentRevision?: number | undefined; message: string }) => Promise<PresetConflictAction> | PresetConflictAction;
 *   reloadLatest?: () => Promise<void>;
 * }} params
 * @returns {Promise<{ data: { name: string; revision?: number }; forced: boolean }>}
 */
export async function savePresetWithOptimisticLock(params) {
    const store = params.store ?? defaultPresetRevisionStore;
    const savePresetFn = params.savePresetFn ?? savePreset;
    const canonicalApiId = normalizePresetApiId(params.apiId);
    const before = store.get(canonicalApiId, params.name);
    const force = params.force === true;
    const expectedRevision = store.resolveExpectedRevision(canonicalApiId, params.name, {
        ...(params.existsLocally !== undefined ? { existsLocally: params.existsLocally } : {}),
        force,
        explicitExpectedRevision: params.expectedRevision,
    });

    try {
        const rawData = await savePresetFn({
            preset: params.preset,
            name: params.name,
            apiId: canonicalApiId,
            ...(force ? { force: true } : {}),
            ...(!force && expectedRevision !== undefined ? { expectedRevision } : {}),
        });
        const savedName = (isPlainObject(rawData) && typeof rawData.name === 'string' && rawData.name)
            ? rawData.name
            : params.name;
        const savedRevision = isPlainObject(rawData) && isValidPresetRevision(rawData.revision)
            ? rawData.revision
            : undefined;
        // A delayed save reply cannot revive a deleted baseline or rewind a newer save.
        const current = store.get(canonicalApiId, savedName);
        if (savedRevision !== undefined && (current === before || (current && savedRevision > current))) {
            store.set(canonicalApiId, savedName, savedRevision);
        }
        return {
            data: savedRevision !== undefined
                ? { name: savedName, revision: savedRevision }
                : { name: savedName },
            forced: force,
        };
    } catch (error) {
        const errorRecord = /** @type {{ status?: unknown; conflict?: unknown; currentRevision?: unknown } | null} */ (
            error && typeof error === 'object' ? error : null
        );
        const status = typeof errorRecord?.status === 'number' ? errorRecord.status : undefined;
        const isConflict = status === 409 || errorRecord?.conflict === true;
        const currentRevision = isValidPresetRevision(errorRecord?.currentRevision)
            ? errorRecord.currentRevision
            : undefined;
        const errorMessage = readSaveErrorMessage(error);

        if (isConflict) {
            const onConflict = params.onConflict;
            const allowPrompt = params.allowConflictPrompt !== false && !force && typeof onConflict === 'function';
            if (!allowPrompt) {
                throw new PresetConflictError(errorMessage, {
                    apiId: canonicalApiId,
                    presetName: params.name,
                    expectedRevision,
                    currentRevision,
                    resolution: 'unresolved',
                });
            }

            const action = await onConflict({
                apiId: canonicalApiId,
                name: params.name,
                expectedRevision,
                currentRevision,
                message: errorMessage,
            });

            if (action === 'reload') {
                if (typeof params.reloadLatest === 'function') {
                    await params.reloadLatest();
                }
                throw new PresetConflictError(errorMessage, {
                    apiId: canonicalApiId,
                    presetName: params.name,
                    expectedRevision,
                    currentRevision,
                    resolution: 'reloaded',
                });
            }

            if (action === 'force') {
                // Single explicit force overwrite attempt; never loop retries on failure.
                return savePresetWithOptimisticLock({
                    apiId: canonicalApiId,
                    name: params.name,
                    preset: params.preset,
                    force: true,
                    allowConflictPrompt: false,
                    store,
                    savePresetFn,
                });
            }

            throw new PresetConflictError(errorMessage, {
                apiId: canonicalApiId,
                presetName: params.name,
                expectedRevision,
                currentRevision,
                resolution: 'cancelled',
            });
        }

        const wrapped = /** @type {Error & { status?: number }} */ (
            new Error(errorMessage || 'Preset could not be saved', { cause: error })
        );
        if (status !== undefined) {
            wrapped.status = status;
        }
        throw wrapped;
    }
}
