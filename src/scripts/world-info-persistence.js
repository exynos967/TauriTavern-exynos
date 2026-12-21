import { invoke } from '../tauri-bridge.js';
import { eventSource, event_types } from './events.js';
import { debounce_timeout } from './constants.js';
import { debounce, cancelDebounce } from './utils.js';
import { StructuredCloneMap } from './util/StructuredCloneMap.js';
import { yieldIfNeeded } from './util/main-thread-yield.js';
import { commandErrorStatus, extractErrorText } from './util/command-error-utils.js';
import { registerLifecycleFlushHandler } from '../tauri/main/services/lifecycle/lifecycle-flush-service.js';
import {
    commitWorldInfoText,
    deleteWorldInfoByName,
    readWorldInfoDocument,
} from '../tauri/main/services/world-info/world-info-ipc.js';
import {
    clearTrackedWorldInfoRevision,
    getTrackedWorldInfoRevision,
    recordWorldInfoRevision,
} from './tauri/world-info/revision.js';

export const WORLD_INFO_CONFLICT_CODE = 'world_info_conflict';

/** Working documents, including edits awaiting persistence. API reads still read disk. */
export const worldInfoCache = new StructuredCloneMap({ cloneOnGet: true, cloneOnSet: false });
const reads = new Map();
const dirty = new Map();
/**
 * Books paused due to optimistic-locking 409 Conflict.
 * Automatic debounced saves are halted for entries in this map until the user
 * either reloads the latest remote document or explicitly confirms a `force: true` overwrite.
 */
const conflictedBooks = new Map();
// Lazily initialized via `var` so circular ESM loads (e.g. world-info.js calling
// onWorldInfoConflict() while world-info-persistence.js is still evaluating) never hit TDZ.
var conflictListeners;
function getConflictListeners() {
    return (conflictListeners ??= new Set());
}
let revision = 0;
// Serialize document writes and deletes.
let writes = Promise.resolve();

const PASSIVE_CONFLICT_FLUSH_REASONS = new Set([
    'worldinfo_debounced_save',
    'worldinfo_editor_switch',
]);

function enqueueWrite(task) {
    const pending = writes.then(task);
    // One failed operation must not prevent a later save or retry.
    writes = pending.catch(() => {});
    return pending;
}

export function isWorldInfoConflictError(error) {
    if (!error) return false;
    if (typeof error === 'object') {
        if (error.code === WORLD_INFO_CONFLICT_CODE || error.status === 409) {
            return true;
        }
        if (error instanceof Error && error.cause !== undefined && commandErrorStatus(error.cause) === 409) {
            return true;
        }
    }
    return commandErrorStatus(error) === 409;
}

function worldInfoOperationError(error, name, operation) {
    const status = commandErrorStatus(error);
    const message = extractErrorText(error);
    const wrapped = new Error(`World info ${operation} failed for "${name}" (${status}): ${message}`, { cause: error });
    if (status === 409) {
        return Object.assign(wrapped, {
            code: WORLD_INFO_CONFLICT_CODE,
            status: 409,
            bookName: name,
            operation,
        });
    }
    return wrapped;
}

function snapshotConflict(entry) {
    if (!entry) return null;
    return {
        name: entry.name,
        operation: entry.operation,
        detectedAt: entry.detectedAt,
        expectedRevision: entry.expectedRevision,
        localData: entry.localData !== undefined ? structuredClone(entry.localData) : undefined,
        localVersion: entry.localVersion,
        error: entry.error,
        message: entry.message,
    };
}

function notifyWorldInfoConflict(conflict, meta = {}) {
    const payload = snapshotConflict(conflict);
    if (!payload) return;
    for (const listener of getConflictListeners()) {
        try {
            listener(payload, meta);
        } catch (listenerError) {
            console.error('World info conflict listener failed', listenerError);
        }
    }
}

export function onWorldInfoConflict(listener) {
    if (typeof listener !== 'function') return () => {};
    const listeners = getConflictListeners();
    listeners.add(listener);
    return () => {
        listeners.delete(listener);
    };
}

export function hasWorldInfoConflict(name) {
    name = String(name ?? '');
    return name !== '' && conflictedBooks.has(name);
}

export function getWorldInfoConflict(name) {
    name = String(name ?? '');
    if (name === '') return null;
    return snapshotConflict(conflictedBooks.get(name));
}

export function listWorldInfoConflicts() {
    return [...conflictedBooks.values()].map(snapshotConflict);
}

function resolveExpectedRevisionForEntry(name, entry) {
    if (entry.force) {
        return undefined;
    }
    if (Number.isSafeInteger(entry.expectedRevision)) {
        return entry.expectedRevision;
    }
    return getTrackedWorldInfoRevision(name);
}

export async function loadWorldInfo(name) {
    name = String(name ?? '');
    if (name === '') return;
    if (worldInfoCache.has(name)) {
        await yieldIfNeeded();
        if (worldInfoCache.has(name)) {
            return worldInfoCache.get(name);
        }
    }
    if (reads.has(name)) return reads.get(name);

    const pending = (async () => {
        let data;
        try {
            data = await readWorldInfoDocument(invoke, name);
        } catch (error) {
            throw worldInfoOperationError(error, name, 'read');
        }
        if (reads.get(name) === pending) worldInfoCache.set(name, data);
        return data;
    })();
    reads.set(name, pending);
    try {
        return await pending;
    } finally {
        if (reads.get(name) === pending) reads.delete(name);
    }
}

/** Preload uncached books concurrently without duplicating in-flight reads. */
export async function prefetchWorldInfos(names) {
    const uniqueNames = new Set();
    for (const rawName of names) {
        const name = String(rawName ?? '');
        if (name !== '' && !worldInfoCache.has(name)) {
            uniqueNames.add(name);
        }
    }
    if (uniqueNames.size === 0) return;
    await Promise.all([...uniqueNames].map((name) => loadWorldInfo(name)));
}

function resolveLatestLocalDataForConflict(name, entry) {
    const latestDirty = dirty.get(name);
    if (latestDirty && latestDirty.revision > entry.revision && latestDirty.data !== undefined) {
        return structuredClone(latestDirty.data);
    }
    if (worldInfoCache.has(name)) {
        const cached = worldInfoCache.get(name);
        if (cached !== undefined) {
            return cached;
        }
    }
    return entry.data !== undefined ? structuredClone(entry.data) : undefined;
}

async function persist(name, entry) {
    // Capture once, when this operation starts, before transport can yield.
    const body = JSON.stringify({ name, data: entry.data });
    const expectedRevision = resolveExpectedRevisionForEntry(name, entry);
    let result;
    try {
        result = await commitWorldInfoText(
            invoke,
            body,
            expectedRevision === undefined ? undefined : { expectedRevision },
        );
    } catch (error) {
        const wrapped = worldInfoOperationError(error, name, 'save');
        if (isWorldInfoConflictError(wrapped)) {
            // Preserve any newer in-flight edit (including via a different object reference)
            // before parking the conflict and removing absorbed non-force dirty entries.
            const latestDirty = dirty.get(name);
            const latestLocalData = resolveLatestLocalDataForConflict(name, entry);
            if (latestDirty && !latestDirty.force) {
                dirty.delete(name);
            }
            const existingConflict = conflictedBooks.get(name);
            const nextLocalVersion = (existingConflict?.localVersion ?? 0) + 1;
            if (latestDirty && latestDirty.force && latestDirty.revision > entry.revision) {
                latestDirty.capturedConflictVersion = nextLocalVersion;
            }
            const conflictRecord = {
                name,
                operation: 'save',
                detectedAt: Date.now(),
                expectedRevision,
                localData: latestLocalData,
                localVersion: nextLocalVersion,
                error: wrapped,
                message: wrapped.message,
            };
            conflictedBooks.set(name, conflictRecord);
            notifyWorldInfoConflict(conflictRecord, { phase: 'detected', reason: 'conflict' });
        } else if (entry.force && conflictedBooks.has(name) && dirty.get(name)?.revision === entry.revision) {
            dirty.delete(name);
        }
        throw wrapped;
    }
    if (Number.isSafeInteger(result?.revision)) {
        recordWorldInfoRevision(name, result.revision);
    } else {
        clearTrackedWorldInfoRevision(name);
    }

    const currentConflict = conflictedBooks.get(name);
    const capturedConflictVersion = entry.capturedConflictVersion ?? 0;
    const hasNewerConflictEdit = Boolean(
        currentConflict
        && currentConflict.localVersion > capturedConflictVersion
        && currentConflict.localData !== undefined,
    );
    conflictedBooks.delete(name);

    const activeDirty = dirty.get(name);
    const isSameDirtyEntry = activeDirty?.revision === entry.revision;
    if (isSameDirtyEntry) {
        dirty.delete(name);
    }

    if (hasNewerConflictEdit) {
        const activeDirtyCoversConflict = !isSameDirtyEntry
            && Boolean(activeDirty)
            && (activeDirty.capturedConflictVersion ?? 0) >= currentConflict.localVersion;
        if (!activeDirtyCoversConflict) {
            const followUpData = structuredClone(currentConflict.localData);
            dirty.set(name, {
                data: followUpData,
                revision: ++revision,
                force: false,
            });
            worldInfoCache.set(name, structuredClone(followUpData));
            saveDebounced();
        }
    }
    return entry.data;
}

const saveDebounced = debounce(() => {
    flushWorldInfoSaves('worldinfo_debounced_save').catch(reportSaveError);
}, debounce_timeout.relaxed);

function reportSaveError(error) {
    console.error(error);
    if (isWorldInfoConflictError(error)) {
        const name = error?.bookName ? `"${error.bookName}"` : 'World Info';
        toastr?.error?.(
            `Version conflict saving ${name}. Auto-save is paused until you reload the latest version or force overwrite.`,
            'World Info Conflict',
        );
        return;
    }
    toastr?.error?.(error?.message ?? String(error));
}

function collectConflictedTargets(names) {
    const targets = names === null ? [...conflictedBooks.keys()] : [...new Set(names)];
    const matched = [];
    for (const rawName of targets) {
        const name = String(rawName ?? '');
        const conflict = conflictedBooks.get(name);
        if (conflict) {
            matched.push(conflict);
        }
    }
    return matched;
}

/** Flush all edits, or just the books needed by a read/generation operation. */
export async function flushWorldInfoSaves(reason = 'worldinfo_flush', names = null, options = {}) {
    if (names === null) cancelDebounce(saveDebounced);
    const skipConflicted = Boolean(options?.skipConflicted) || PASSIVE_CONFLICT_FLUSH_REASONS.has(reason);
    const failures = [];
    const failedBooks = new Set();
    const dirtyTargets = names === null ? [...dirty.keys()] : names;
    for (const name of dirtyTargets) {
        try {
            const data = await enqueueWrite(() => {
                const entry = dirty.get(name);
                if (!entry) return undefined;
                if (conflictedBooks.has(name) && !entry.force) {
                    const conflict = conflictedBooks.get(name);
                    if (conflict && entry.data !== undefined) {
                        conflict.localData = structuredClone(entry.data);
                        conflict.localVersion = (conflict.localVersion ?? 0) + 1;
                    }
                    dirty.delete(name);
                    return undefined;
                }
                return persist(name, entry);
            });
            // Observers can save again; do not hold the write queue while awaiting them.
            if (data !== undefined) await eventSource.emit(event_types.WORLDINFO_UPDATED, name, data);
        } catch (error) {
            failedBooks.add(String(name ?? ''));
            failures.push(error);
        }
    }

    if (!skipConflicted) {
        for (const conflict of collectConflictedTargets(names)) {
            if (failedBooks.has(conflict.name)) continue;
            notifyWorldInfoConflict(conflict, { phase: 'blocked', reason });
            failures.push(conflict.error);
        }
    }

    if (failures.length === 1) throw failures[0];
    if (failures.length > 1) {
        throw new AggregateError(failures, `World info saves failed (${reason})`);
    }
}

export async function saveWorldInfo(name, data, immediately = false, options = {}) {
    name = String(name ?? '');
    if (name === '' || !data) return;

    const force = Boolean(options?.force);
    const explicitExpectedRevision = Number.isSafeInteger(options?.expectedRevision)
        ? options.expectedRevision
        : undefined;

    reads.delete(name);
    worldInfoCache.set(name, data);

    const existingConflict = conflictedBooks.get(name);
    if (existingConflict && !force) {
        // Keep the user's latest local edits safe without re-entering the 409 retry livelock.
        existingConflict.localData = structuredClone(data);
        existingConflict.localVersion = (existingConflict.localVersion ?? 0) + 1;
        const latestDirty = dirty.get(name);
        if (latestDirty && !latestDirty.force) {
            dirty.delete(name);
        }
        if (immediately) {
            notifyWorldInfoConflict(existingConflict, { phase: 'blocked', reason: 'worldinfo_immediate_save' });
            reportSaveError(existingConflict.error);
            throw existingConflict.error;
        }
        return;
    }

    const capturedConflictVersion = Number.isSafeInteger(options?.capturedConflictVersion)
        ? options.capturedConflictVersion
        : (existingConflict?.localVersion ?? 0);
    const entry = { data, revision: ++revision, force, capturedConflictVersion };
    if (explicitExpectedRevision !== undefined) {
        entry.expectedRevision = explicitExpectedRevision;
    }
    dirty.set(name, entry);
    if (immediately) {
        try {
            await flushWorldInfoSaves('worldinfo_immediate_save', [name]);
        } catch (error) {
            reportSaveError(error);
            throw error;
        }
    } else {
        saveDebounced();
    }
}

/** Discard the working document, pending edits, and any paused conflict state. */
export function discardWorldInfoDocument(name) {
    name = String(name ?? '');
    dirty.delete(name);
    reads.delete(name);
    worldInfoCache.delete(name);
    conflictedBooks.delete(name);
    clearTrackedWorldInfoRevision(name);
}

/**
 * Recovery path 1: discard conflicted local cache & stale revision, then reload
 * the latest authoritative remote document from a single snapshot.
 */
export async function reloadWorldInfoFromDisk(name) {
    name = String(name ?? '');
    if (name === '') return undefined;
    await enqueueWrite(() => {
        discardWorldInfoDocument(name);
    });
    return loadWorldInfo(name);
}

/**
 * Recovery path 2: after explicit user confirmation, overwrite the remote document
 * with `force: true` (never silently re-reading and replaying stale content) and
 * establish a clean new revision baseline.
 */
export async function forceOverwriteWorldInfo(name, dataOverride = undefined) {
    name = String(name ?? '');
    if (name === '') return undefined;
    const conflict = conflictedBooks.get(name);
    const latestDirty = dirty.get(name);
    const capturedConflictVersion = conflict?.localVersion ?? 0;
    const conflictHasNewerEdit = Boolean(
        conflict
        && conflict.localData !== undefined
        && conflict.localVersion > (latestDirty?.capturedConflictVersion ?? 0),
    );
    const localDocument = dataOverride
        ?? (conflictHasNewerEdit
            ? structuredClone(conflict.localData)
            : (latestDirty?.data !== undefined ? structuredClone(latestDirty.data) : undefined))
        ?? (conflict?.localData !== undefined ? structuredClone(conflict.localData) : undefined)
        ?? worldInfoCache.get(name);
    if (!localDocument) {
        throw new Error(`No local world info copy available to force overwrite "${name}"`);
    }
    await saveWorldInfo(name, localDocument, true, { force: true, capturedConflictVersion });
    return worldInfoCache.get(name);
}

export function deleteWorldInfoDocument(name, options = {}) {
    name = String(name ?? '');
    return enqueueWrite(async () => {
        const force = Boolean(options?.force);
        const explicitExpectedRevision = Number.isSafeInteger(options?.expectedRevision)
            ? options.expectedRevision
            : undefined;
        const expectedRevision = force
            ? undefined
            : (explicitExpectedRevision ?? getTrackedWorldInfoRevision(name));
        try {
            await deleteWorldInfoByName(
                invoke,
                name,
                expectedRevision === undefined ? undefined : { expectedRevision },
            );
        } catch (error) {
            const wrapped = worldInfoOperationError(error, name, 'delete');
            if (isWorldInfoConflictError(wrapped)) {
                const latestDirty = dirty.get(name);
                const existingConflict = conflictedBooks.get(name);
                const localCopy = latestDirty?.data !== undefined
                    ? structuredClone(latestDirty.data)
                    : (worldInfoCache.has(name)
                        ? worldInfoCache.get(name)
                        : (existingConflict?.localData !== undefined
                            ? structuredClone(existingConflict.localData)
                            : undefined));
                if (latestDirty && !latestDirty.force) {
                    dirty.delete(name);
                }
                const nextLocalVersion = (existingConflict?.localVersion ?? 0) + 1;
                if (latestDirty && latestDirty.force) {
                    latestDirty.capturedConflictVersion = nextLocalVersion;
                }
                const conflictRecord = {
                    name,
                    operation: 'delete',
                    detectedAt: Date.now(),
                    expectedRevision,
                    localData: localCopy,
                    localVersion: nextLocalVersion,
                    error: wrapped,
                    message: wrapped.message,
                };
                conflictedBooks.set(name, conflictRecord);
                notifyWorldInfoConflict(conflictRecord, { phase: 'detected', reason: 'delete_conflict' });
                toastr?.error?.(
                    `Delete aborted for "${name}": it was modified elsewhere. Reload the latest version before deleting.`,
                    'World Info Conflict',
                );
                if (options?.throwOnConflict) {
                    throw wrapped;
                }
            }
            return false;
        }
        discardWorldInfoDocument(name);
        return true;
    });
}

// Iframe listeners read world info from disk through /api, so flush pending edits first.
for (const event of [
    event_types.CHAT_CHANGED,
    event_types.CHAT_LOADED,
    event_types.GENERATION_STARTED,
    event_types.GENERATE_BEFORE_COMBINE_PROMPTS,
]) {
    eventSource.makeFirst(event, () => flushWorldInfoSaves(`event:${event}`));
}

registerLifecycleFlushHandler('world-info', reason => {
    if (!dirty.size) return Promise.resolve();
    return flushWorldInfoSaves(reason, null, { skipConflicted: true }).catch(reportSaveError);
});
