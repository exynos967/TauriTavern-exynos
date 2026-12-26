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
    deleteWorldInfoEntries,
    isUnsupportedCommandError,
    readWorldInfoDocument,
    upsertWorldInfoRawEntries,
} from '../tauri/main/services/world-info/world-info-ipc.js';
import {
    clearTrackedWorldInfoRevision,
    getTrackedWorldInfoRevision,
    recordWorldInfoRevision,
    registerWorldInfoExternalWriteReconciler,
} from './tauri/world-info/revision.js';

export const WORLD_INFO_CONFLICT_CODE = 'world_info_conflict';
const MAX_CLEAN_WORLD_INFO_CACHE_BOOKS = 16;
/** Approximate char-unit budget (~48 MB UTF-16) for clean resident worldbooks. */
const MAX_CLEAN_WORLD_INFO_CACHE_BYTES = 24 * 1024 * 1024;
const ESTIMATED_WORLD_ENTRY_OVERHEAD = 256;

/** Working documents, including edits awaiting persistence. API reads still read disk. */
export const worldInfoCache = new StructuredCloneMap({ cloneOnGet: true, cloneOnSet: false });
/** Tracks internally owned document objects stored in `worldInfoCache` that were never exposed directly to callers. */
const ownedCacheDocs = new WeakSet();
/** Lazily computed estimated char-unit size keyed by owned cached document object (GC-tracked, invalidated on write). */
const worldInfoCacheSizes = new WeakMap();
/** Lazily captured pre-mutation full-document baseline per book while saves/conflicts are active. */
const committedDocs = new Map();
const reads = new Map();
/** Refcounts of book names currently pinned by active `prefetchWorldInfos` batches. */
const activePrefetchPins = new Map();
/** Per-book FIFO queue of pending (and currently in-flight at head) save mutations. */
const pendingQueues = new Map();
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
let queueSequence = 0;
// Serialize document writes and deletes.
let writes = Promise.resolve();

function getPendingQueue(name) {
    return pendingQueues.get(name);
}

function getHeadPending(name) {
    const queue = pendingQueues.get(name);
    return queue && queue.length > 0 ? queue[0] : undefined;
}

function getTailPending(name) {
    const queue = pendingQueues.get(name);
    return queue && queue.length > 0 ? queue[queue.length - 1] : undefined;
}

function getLatestNonForcePending(name) {
    const queue = pendingQueues.get(name);
    if (!queue) return undefined;
    for (let i = queue.length - 1; i >= 0; i--) {
        if (!queue[i].force) return queue[i];
    }
    return undefined;
}

function enqueuePendingEntry(name, entry) {
    let queue = pendingQueues.get(name);
    if (!queue) {
        queue = [];
        pendingQueues.set(name, queue);
    }
    queue.push(entry);
}

function removePendingEntry(name, targetEntry) {
    const queue = pendingQueues.get(name);
    if (!queue) return;
    const index = queue.indexOf(targetEntry);
    if (index >= 0) {
        queue.splice(index, 1);
    }
    if (queue.length === 0) {
        pendingQueues.delete(name);
    }
}

function dropNonForcePendingEntries(name, { preserveInFlight = false } = {}) {
    const queue = pendingQueues.get(name);
    if (!queue) return;
    const retained = queue.filter((item) => item.force || (preserveInFlight && item.inFlight));
    if (retained.length === 0) {
        pendingQueues.delete(name);
    } else if (retained.length !== queue.length) {
        pendingQueues.set(name, retained);
    }
}

function freezePendingSnapshot(entry) {
    if (!entry || entry.snapshotFrozen) return;
    if (entry.data !== undefined) {
        entry.data = structuredClone(entry.data);
    }
    entry.snapshotFrozen = true;
}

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

function estimateStringListLength(list) {
    if (!Array.isArray(list)) return 0;
    let total = 0;
    for (let i = 0; i < list.length; i++) {
        const item = list[i];
        if (typeof item === 'string') {
            total += item.length;
        }
    }
    return total;
}

function estimateWorldEntrySize(entry) {
    if (!entry || typeof entry !== 'object') return 0;
    let size = ESTIMATED_WORLD_ENTRY_OVERHEAD;
    if (typeof entry.content === 'string') size += entry.content.length;
    if (typeof entry.comment === 'string') size += entry.comment.length;
    if (typeof entry.outletName === 'string') size += entry.outletName.length;
    if (typeof entry.group === 'string') size += entry.group.length;
    if (typeof entry.name === 'string') size += entry.name.length;
    size += estimateStringListLength(entry.key);
    size += estimateStringListLength(entry.keysecondary);
    size += estimateStringListLength(entry.keys);
    size += estimateStringListLength(entry.secondary_keys);
    size += estimateStringListLength(entry.triggers);
    size += estimateStringListLength(entry.decorators);
    return size;
}

function estimateWorldEntriesCollectionSize(entries) {
    if (!entries || typeof entries !== 'object') return 0;
    let size = 0;
    if (Array.isArray(entries)) {
        for (let i = 0; i < entries.length; i++) {
            size += estimateWorldEntrySize(entries[i]);
        }
        return size;
    }
    for (const key of Object.keys(entries)) {
        size += key.length + estimateWorldEntrySize(entries[key]);
    }
    return size;
}

function estimateWorldInfoDocumentSize(doc) {
    if (!doc || typeof doc !== 'object') return 0;
    let size = 64;
    if (typeof doc.name === 'string') size += doc.name.length;
    size += estimateWorldEntriesCollectionSize(doc.entries);
    if (doc.originalData && typeof doc.originalData === 'object') {
        if (typeof doc.originalData.name === 'string') size += doc.originalData.name.length;
        size += estimateWorldEntriesCollectionSize(doc.originalData.entries);
    }
    return size;
}

function invalidateWorldInfoCacheSize(doc) {
    if (doc && typeof doc === 'object') {
        worldInfoCacheSizes.delete(doc);
    }
}

function getWorldInfoCacheEntrySize(name) {
    if (!worldInfoCache.has(name)) return 0;
    const doc = Map.prototype.get.call(worldInfoCache, name);
    if (!doc || typeof doc !== 'object') return 0;
    if (!ownedCacheDocs.has(doc)) {
        return estimateWorldInfoDocumentSize(doc);
    }
    let size = worldInfoCacheSizes.get(doc);
    if (size === undefined) {
        size = estimateWorldInfoDocumentSize(doc);
        worldInfoCacheSizes.set(doc, size);
    }
    return size;
}

function touchWorldInfoCacheKey(name) {
    if (!worldInfoCache.has(name)) return;
    const raw = Map.prototype.get.call(worldInfoCache, name);
    Map.prototype.delete.call(worldInfoCache, name);
    Map.prototype.set.call(worldInfoCache, name, raw);
}

function setWorldInfoCacheEntry(name, value, { owned = false } = {}) {
    const previous = Map.prototype.get.call(worldInfoCache, name);
    invalidateWorldInfoCacheSize(previous);
    worldInfoCache.delete(name);
    worldInfoCache.set(name, value);
    if (value && typeof value === 'object') {
        if (owned) {
            ownedCacheDocs.add(value);
        } else {
            ownedCacheDocs.delete(value);
        }
        invalidateWorldInfoCacheSize(value);
    }
}

function deleteWorldInfoCacheEntry(name) {
    const previous = Map.prototype.get.call(worldInfoCache, name);
    invalidateWorldInfoCacheSize(previous);
    worldInfoCache.delete(name);
}

function ensureCommittedDocBaseline(name) {
    if (!committedDocs.has(name) && !pendingQueues.has(name) && !conflictedBooks.has(name) && worldInfoCache.has(name)) {
        const raw = Map.prototype.get.call(worldInfoCache, name);
        // Transfer internally owned snapshots directly without cloning the whole book; external cache entries still clone.
        committedDocs.set(name, raw && typeof raw === 'object' && ownedCacheDocs.has(raw) ? raw : worldInfoCache.get(name));
    }
}

function pinPrefetchBooks(names) {
    for (const name of names) {
        activePrefetchPins.set(name, (activePrefetchPins.get(name) ?? 0) + 1);
    }
}

function unpinPrefetchBooks(names) {
    for (const name of names) {
        const next = (activePrefetchPins.get(name) ?? 0) - 1;
        if (next <= 0) {
            activePrefetchPins.delete(name);
        } else {
            activePrefetchPins.set(name, next);
        }
    }
}

function isWorldInfoCacheDirtyOrInFlight(name) {
    return pendingQueues.has(name) || conflictedBooks.has(name) || reads.has(name);
}

function isWorldInfoCacheEntryProtected(name) {
    return isWorldInfoCacheDirtyOrInFlight(name) || activePrefetchPins.has(name);
}

function evictCleanWorldInfoCacheIfNeeded() {
    if (worldInfoCache.size <= 1) {
        return;
    }
    let cleanCount = 0;
    let cleanBytes = 0;
    for (const key of worldInfoCache.keys()) {
        if (!isWorldInfoCacheDirtyOrInFlight(key)) {
            cleanCount++;
            cleanBytes += getWorldInfoCacheEntrySize(key);
        }
    }
    const needsEviction = () => (
        cleanCount > MAX_CLEAN_WORLD_INFO_CACHE_BOOKS
        || (cleanCount > 1 && cleanBytes > MAX_CLEAN_WORLD_INFO_CACHE_BYTES)
    );
    if (!needsEviction()) {
        return;
    }
    for (const key of worldInfoCache.keys()) {
        if (!needsEviction()) {
            break;
        }
        if (isWorldInfoCacheEntryProtected(key)) {
            continue;
        }
        const entrySize = getWorldInfoCacheEntrySize(key);
        deleteWorldInfoCacheEntry(key);
        committedDocs.delete(key);
        cleanCount--;
        cleanBytes = Math.max(0, cleanBytes - entrySize);
    }
}

async function ensureWorldInfoCached(name) {
    const existingRead = reads.get(name);
    if (existingRead) return existingRead;

    const pending = (async () => {
        let data;
        try {
            data = await readWorldInfoDocument(invoke, name);
        } catch (error) {
            throw worldInfoOperationError(error, name, 'read');
        }
        const stillCurrent = reads.get(name) === pending;
        if (stillCurrent) {
            reads.delete(name);
            setWorldInfoCacheEntry(name, data, { owned: true });
            evictCleanWorldInfoCacheIfNeeded();
        }
        return { data, cached: stillCurrent };
    })();
    reads.set(name, pending);
    try {
        return await pending;
    } finally {
        if (reads.get(name) === pending) reads.delete(name);
    }
}

export async function loadWorldInfo(name) {
    name = String(name ?? '');
    if (name === '') return;
    if (worldInfoCache.has(name)) {
        await yieldIfNeeded();
        if (worldInfoCache.has(name)) {
            touchWorldInfoCacheKey(name);
            return worldInfoCache.get(name);
        }
    }
    const { data, cached } = await ensureWorldInfoCached(name);
    if (cached && worldInfoCache.has(name)) {
        touchWorldInfoCacheKey(name);
        return worldInfoCache.get(name);
    }
    return structuredClone(data);
}

/** Preload uncached books concurrently without duplicating in-flight reads. */
export async function prefetchWorldInfos(names) {
    const batchNames = new Set();
    const uncachedNames = [];
    for (const rawName of names) {
        const name = String(rawName ?? '');
        if (name === '' || batchNames.has(name)) {
            continue;
        }
        batchNames.add(name);
        if (worldInfoCache.has(name)) {
            touchWorldInfoCacheKey(name);
        } else {
            uncachedNames.push(name);
        }
    }
    if (uncachedNames.length === 0) return;
    pinPrefetchBooks(batchNames);
    try {
        await Promise.all(uncachedNames.map((name) => ensureWorldInfoCached(name)));
    } finally {
        unpinPrefetchBooks(batchNames);
    }
}

function resolveLatestLocalDataForConflict(name, entry) {
    const latestPending = getTailPending(name);
    if (latestPending && latestPending.revision > entry.revision && latestPending.data !== undefined) {
        return structuredClone(latestPending.data);
    }
    if (worldInfoCache.has(name)) {
        const cached = worldInfoCache.get(name);
        if (cached !== undefined) {
            return cached;
        }
    }
    return entry.data !== undefined ? structuredClone(entry.data) : undefined;
}

function normalizeOriginalEntryUid(uid) {
    if (uid === undefined || uid === null) return null;
    const key = String(uid).trim();
    return key === '' ? null : key;
}

function matchesOriginalWorldEntry(entry, targetKey) {
    if (!entry || typeof entry !== 'object') return false;
    const rawId = entry.uid ?? entry.id;
    return rawId !== undefined && rawId !== null && String(rawId).trim() === targetKey;
}

function findOriginalWorldEntryObjectKey(entries, targetKey) {
    if (Object.hasOwn(entries, targetKey)) {
        return targetKey;
    }
    for (const [entryKey, entry] of Object.entries(entries)) {
        if (matchesOriginalWorldEntry(entry, targetKey)) {
            return entryKey;
        }
    }
    return undefined;
}

/**
 * Looks up the mutable entry inside `data.originalData.entries` matching `uid`,
 * supporting plain-object maps (`{ "17": {...} }`) as well as arrays with numeric/string
 * `uid` or `id` fields (`[{ uid: 17 }]`, `[{ uid: "17" }]`, `[{ id: 17 }]`, `[{ id: "17" }]`).
 */
export function getOriginalWorldEntry(data, uid) {
    const targetKey = normalizeOriginalEntryUid(uid);
    const entries = data?.originalData?.entries;
    if (targetKey === null || !entries || typeof entries !== 'object') {
        return undefined;
    }
    if (Array.isArray(entries)) {
        return entries.find((entry) => matchesOriginalWorldEntry(entry, targetKey));
    }
    const key = findOriginalWorldEntryObjectKey(entries, targetKey);
    if (key === undefined) return undefined;
    const match = entries[key];
    return (match && typeof match === 'object') ? match : undefined;
}

/**
 * Deletes every entry inside `data.originalData.entries` matching `uid`,
 * consistently handling both plain-object maps and array representations.
 */
export function deleteOriginalWorldEntry(data, uid) {
    const targetKey = normalizeOriginalEntryUid(uid);
    const entries = data?.originalData?.entries;
    if (targetKey === null || !entries || typeof entries !== 'object') {
        return;
    }
    if (Array.isArray(entries)) {
        for (let i = entries.length - 1; i >= 0; i--) {
            if (matchesOriginalWorldEntry(entries[i], targetKey)) {
                entries.splice(i, 1);
            }
        }
        return;
    }
    if (Object.hasOwn(entries, targetKey)) {
        delete entries[targetKey];
    }
    for (const [entryKey, entry] of Object.entries(entries)) {
        if (matchesOriginalWorldEntry(entry, targetKey)) {
            delete entries[entryKey];
        }
    }
}

function extractOriginalDataEntries(data, entryKeys) {
    const origEntries = data?.originalData?.entries;
    if (!origEntries || typeof origEntries !== 'object') {
        return undefined;
    }
    const patch = {};
    let count = 0;
    if (Array.isArray(origEntries)) {
        for (const key of entryKeys) {
            const normalizedKey = normalizeOriginalEntryUid(key);
            const rawUid = normalizeOriginalEntryUid(data.entries?.[key]?.uid);
            const match = origEntries.find((item) => (
                (normalizedKey !== null && matchesOriginalWorldEntry(item, normalizedKey))
                || (rawUid !== null && rawUid !== normalizedKey && matchesOriginalWorldEntry(item, rawUid))
            ));
            if (match !== undefined) {
                patch[key] = structuredClone(match);
                count++;
            }
        }
    } else {
        for (const key of entryKeys) {
            const normalizedKey = normalizeOriginalEntryUid(key);
            const rawUid = normalizeOriginalEntryUid(data.entries?.[key]?.uid);
            let matchedKey = Object.hasOwn(origEntries, key) ? key : undefined;
            if (matchedKey === undefined && normalizedKey !== null) {
                matchedKey = findOriginalWorldEntryObjectKey(origEntries, normalizedKey);
            }
            if (matchedKey === undefined && rawUid !== null && rawUid !== normalizedKey) {
                matchedKey = findOriginalWorldEntryObjectKey(origEntries, rawUid);
            }
            if (matchedKey !== undefined) {
                const candidate = origEntries[matchedKey];
                if (candidate && typeof candidate === 'object') {
                    patch[matchedKey] = structuredClone(candidate);
                    count++;
                }
            }
        }
    }
    return count > 0 ? patch : undefined;
}

function captureIncrementalEntrySnapshots(entry, data, upsertKeys) {
    if (!entry || entry.mode !== 'incremental') return;
    entry.upsertSnapshots ??= new Map();
    entry.originalDataSnapshots ??= new Map();
    const entriesMap = data?.entries;
    for (const key of upsertKeys ?? []) {
        if (entriesMap && Object.hasOwn(entriesMap, key) && entriesMap[key] && typeof entriesMap[key] === 'object') {
            entry.upsertSnapshots.set(key, structuredClone(entriesMap[key]));
            const origPatch = extractOriginalDataEntries(data, [key]);
            if (origPatch) {
                const [patchKey] = Object.keys(origPatch);
                entry.originalDataSnapshots.set(key, patchKey !== undefined
                    ? { patchKey, value: structuredClone(origPatch[patchKey]) }
                    : null);
            } else {
                entry.originalDataSnapshots.set(key, null);
            }
        }
    }
}

function buildIncrementalPlan(entry) {
    const deleteUids = [...entry.deleteUids.values()];
    const rawEntries = [];
    const entriesMap = entry.data?.entries;
    const originalDataPatch = {};
    let originalDataCount = 0;
    const fallbackOriginalKeys = [];
    for (const key of entry.upsertKeys) {
        const snap = entry.upsertSnapshots?.get(key);
        const source = snap !== undefined
            ? snap
            : (entriesMap && Object.hasOwn(entriesMap, key) ? entriesMap[key] : undefined);
        if (!source || typeof source !== 'object') {
            return null;
        }
        rawEntries.push({
            entryKey: key,
            rawEntry: structuredClone(source),
        });
        if (entry.originalDataSnapshots?.has(key)) {
            const origSnap = entry.originalDataSnapshots.get(key);
            if (origSnap && origSnap.patchKey !== undefined) {
                originalDataPatch[origSnap.patchKey] = structuredClone(origSnap.value);
                originalDataCount++;
            }
        } else {
            fallbackOriginalKeys.push(key);
        }
    }
    if (deleteUids.length === 0 && rawEntries.length === 0) {
        return null;
    }
    if (fallbackOriginalKeys.length > 0) {
        const fallbackPatch = extractOriginalDataEntries(entry.data, fallbackOriginalKeys);
        if (fallbackPatch) {
            for (const [patchKey, value] of Object.entries(fallbackPatch)) {
                originalDataPatch[patchKey] = value;
                originalDataCount++;
            }
        }
    }
    return {
        deleteUids,
        syncOriginalData: Boolean(entry.syncOriginalDataOnDelete),
        rawEntries,
        originalDataEntries: originalDataCount > 0 ? originalDataPatch : undefined,
    };
}

function mergeFailedEntryIntoPending(failedEntry, pendingEntry, { deleteCompleted = false } = {}) {
    if (pendingEntry.mode === 'full') return;
    if (failedEntry.mode === 'full') {
        pendingEntry.mode = 'full';
        pendingEntry.upsertKeys.clear();
        pendingEntry.deleteUids.clear();
        pendingEntry.upsertSnapshots?.clear();
        pendingEntry.originalDataSnapshots?.clear();
        pendingEntry.syncOriginalDataOnDelete = false;
        return;
    }
    if (!deleteCompleted) {
        for (const [key, uid] of failedEntry.deleteUids) {
            if (!pendingEntry.upsertKeys.has(key)) {
                pendingEntry.deleteUids.set(key, uid);
            }
        }
        if (failedEntry.syncOriginalDataOnDelete) {
            pendingEntry.syncOriginalDataOnDelete = true;
        }
    }
    pendingEntry.upsertSnapshots ??= new Map();
    pendingEntry.originalDataSnapshots ??= new Map();
    if (!pendingEntry.fallbackBaseData && failedEntry.fallbackBaseData) {
        pendingEntry.fallbackBaseData = structuredClone(failedEntry.fallbackBaseData);
    }
    for (const key of failedEntry.upsertKeys) {
        if (!pendingEntry.deleteUids.has(key)) {
            const alreadyInPending = pendingEntry.upsertKeys.has(key);
            pendingEntry.upsertKeys.add(key);
            if (!alreadyInPending) {
                if (failedEntry.upsertSnapshots?.has(key)) {
                    pendingEntry.upsertSnapshots.set(key, structuredClone(failedEntry.upsertSnapshots.get(key)));
                }
                if (failedEntry.originalDataSnapshots?.has(key)) {
                    const origSnap = failedEntry.originalDataSnapshots.get(key);
                    pendingEntry.originalDataSnapshots.set(key, origSnap ? structuredClone(origSnap) : null);
                }
            }
        }
    }
}

function applyIncrementalMutations(base, entry, { cloneOriginalEntries = true } = {}) {
    base.entries ??= {};
    for (const [key, uid] of entry.deleteUids) {
        delete base.entries[key];
        if (entry.syncOriginalDataOnDelete) {
            deleteOriginalWorldEntry(base, uid);
        }
    }
    for (const [key, snap] of entry.upsertSnapshots ?? []) {
        base.entries[key] = structuredClone(snap);
        const origSnap = entry.originalDataSnapshots?.get(key);
        if (origSnap && base.originalData?.entries) {
            const origEntries = base.originalData.entries;
            if (Array.isArray(origEntries)) {
                const targetKey = normalizeOriginalEntryUid(origSnap.patchKey);
                const idx = targetKey !== null
                    ? origEntries.findIndex((item) => matchesOriginalWorldEntry(item, targetKey))
                    : -1;
                const value = cloneOriginalEntries ? structuredClone(origSnap.value) : origSnap.value;
                if (idx >= 0) origEntries[idx] = value;
                else origEntries.push(value);
            } else if (typeof origEntries === 'object') {
                origEntries[origSnap.patchKey] = cloneOriginalEntries ? structuredClone(origSnap.value) : origSnap.value;
            }
        }
    }
    return base;
}

function materializeFullDataForFallback(name, entry) {
    if (entry.mode !== 'incremental') {
        return entry.data;
    }
    // Always reconstruct incremental fallback payloads from the last committed baseline
    // (when known) plus this entry's enqueue-time snapshots, never trusting `entry.data`
    // after `snapshotFrozen` because a later incompatible edit may have mutated the shared
    // document before `freezePendingSnapshot` ran.
    const base = committedDocs.has(name)
        ? structuredClone(committedDocs.get(name))
        : structuredClone(entry.fallbackBaseData ?? entry.data);
    return applyIncrementalMutations(base, entry);
}

/**
 * Updates the exclusively-owned committed baseline after a successful incremental persist using
 * shallow structural sharing for unchanged entries instead of deep-cloning the entire worldbook.
 */
function applyIncrementalCommitToBaseline(name, entry) {
    const hasCommitted = committedDocs.has(name);
    const source = hasCommitted ? committedDocs.get(name) : entry.fallbackBaseData;
    if (!source || typeof source !== 'object') {
        return materializeFullDataForFallback(name, entry);
    }
    const next = {
        ...source,
        entries: source.entries && typeof source.entries === 'object' ? { ...source.entries } : {},
    };
    const touchesOriginal = (entry.originalDataSnapshots?.size ?? 0) > 0
        || (entry.deleteUids.size > 0 && entry.syncOriginalDataOnDelete);
    if (touchesOriginal && source.originalData && typeof source.originalData === 'object') {
        const origEntries = source.originalData.entries;
        next.originalData = {
            ...source.originalData,
            ...(Array.isArray(origEntries)
                ? { entries: origEntries.slice() }
                : (origEntries && typeof origEntries === 'object' ? { entries: { ...origEntries } } : {})),
        };
    }
    return applyIncrementalMutations(next, entry);
}

async function executeIncrementalPlan(name, entry, plan, progress) {
    let latestResult = undefined;

    const fallbackToFullCommit = async () => {
        const body = JSON.stringify({ name, data: materializeFullDataForFallback(name, entry) });
        return commitWorldInfoText(
            invoke,
            body,
            progress.currentExpectedRevision === undefined
                ? undefined
                : { expectedRevision: progress.currentExpectedRevision },
        );
    };

    if (plan.deleteUids.length > 0) {
        try {
            latestResult = await deleteWorldInfoEntries(invoke, name, plan.deleteUids, {
                expectedRevision: progress.currentExpectedRevision,
                syncOriginalData: plan.syncOriginalData,
            });
        } catch (error) {
            if (isUnsupportedCommandError(error)) {
                return fallbackToFullCommit();
            }
            throw error;
        }
        progress.deleteCompleted = true;
        const baseline = committedDocs.get(name);
        if (baseline) {
            baseline.entries ??= {};
            for (const uid of plan.deleteUids) {
                delete baseline.entries[String(uid)];
                if (plan.syncOriginalData) {
                    deleteOriginalWorldEntry(baseline, uid);
                }
            }
        }
        if (Number.isSafeInteger(latestResult?.revision)) {
            recordWorldInfoRevision(name, latestResult.revision);
            progress.currentExpectedRevision = latestResult.revision;
        } else {
            clearTrackedWorldInfoRevision(name);
            progress.currentExpectedRevision = undefined;
        }
    }

    if (plan.rawEntries.length > 0) {
        try {
            latestResult = await upsertWorldInfoRawEntries(invoke, name, plan.rawEntries, {
                expectedRevision: progress.currentExpectedRevision,
                originalDataEntries: plan.originalDataEntries,
            });
        } catch (error) {
            if (isUnsupportedCommandError(error)) {
                return fallbackToFullCommit();
            }
            throw error;
        }
    }

    return latestResult;
}

async function persist(name, entry) {
    entry.inFlight = true;
    // Capture once, when this operation starts, before transport can yield.
    const expectedRevision = resolveExpectedRevisionForEntry(name, entry);
    const incrementalPlan = (!entry.force && entry.mode === 'incremental')
        ? buildIncrementalPlan(entry)
        : null;
    const fullBody = incrementalPlan === null ? JSON.stringify({ name, data: entry.data }) : null;
    const progress = {
        deleteCompleted: false,
        currentExpectedRevision: expectedRevision,
    };
    let result;
    try {
        if (incrementalPlan !== null) {
            result = await executeIncrementalPlan(name, entry, incrementalPlan, progress);
        } else {
            result = await commitWorldInfoText(
                invoke,
                fullBody,
                expectedRevision === undefined ? undefined : { expectedRevision },
            );
        }
    } catch (error) {
        entry.inFlight = false;
        const wrapped = worldInfoOperationError(error, name, 'save');
        if (isWorldInfoConflictError(wrapped)) {
            // Preserve any newer in-flight edit (including via a different object reference)
            // before parking the conflict and removing absorbed non-force pending entries.
            const latestLocalData = resolveLatestLocalDataForConflict(name, entry);
            const queue = getPendingQueue(name);
            const trailingForceEntries = queue
                ? queue.filter((item) => item.force && item.revision > entry.revision)
                : [];
            dropNonForcePendingEntries(name);
            if (entry.force) {
                removePendingEntry(name, entry);
            }
            const existingConflict = conflictedBooks.get(name);
            const nextLocalVersion = (existingConflict?.localVersion ?? 0) + 1;
            for (const forceItem of trailingForceEntries) {
                forceItem.capturedConflictVersion = nextLocalVersion;
            }
            const conflictRecord = {
                name,
                operation: 'save',
                detectedAt: Date.now(),
                expectedRevision: progress.currentExpectedRevision,
                localData: latestLocalData,
                localVersion: nextLocalVersion,
                error: wrapped,
                message: wrapped.message,
            };
            conflictedBooks.set(name, conflictRecord);
            notifyWorldInfoConflict(conflictRecord, { phase: 'detected', reason: 'conflict' });
        } else if (entry.force && conflictedBooks.has(name)) {
            removePendingEntry(name, entry);
        } else {
            if (progress.deleteCompleted) {
                if (entry.mode === 'incremental') {
                    entry.deleteUids.clear();
                    entry.syncOriginalDataOnDelete = false;
                }
                if (entry.expectedRevision !== undefined) {
                    if (Number.isSafeInteger(progress.currentExpectedRevision)) {
                        entry.expectedRevision = progress.currentExpectedRevision;
                    } else {
                        delete entry.expectedRevision;
                    }
                }
            }
            const queue = getPendingQueue(name);
            const nextEntry = queue && queue[0] === entry ? queue[1] : undefined;
            const canMergeIntoNext = Boolean(
                nextEntry
                && !entry.force
                && !nextEntry.force
                && (nextEntry.expectedRevision === undefined || nextEntry.expectedRevision === entry.expectedRevision),
            );
            if (canMergeIntoNext) {
                mergeFailedEntryIntoPending(entry, nextEntry, { deleteCompleted: progress.deleteCompleted });
                if (nextEntry.expectedRevision === undefined && Number.isSafeInteger(entry.expectedRevision)) {
                    nextEntry.expectedRevision = entry.expectedRevision;
                }
                removePendingEntry(name, entry);
            }
        }
        throw wrapped;
    }
    entry.inFlight = false;
    if (Number.isSafeInteger(result?.revision)) {
        recordWorldInfoRevision(name, result.revision);
    } else {
        clearTrackedWorldInfoRevision(name);
    }
    const committedSnapshot = entry.mode === 'incremental'
        ? applyIncrementalCommitToBaseline(name, entry)
        : structuredClone(entry.data);

    const currentConflict = conflictedBooks.get(name);
    const capturedConflictVersion = entry.capturedConflictVersion ?? 0;
    const hasNewerConflictEdit = Boolean(
        currentConflict
        && currentConflict.localVersion > capturedConflictVersion
        && currentConflict.localData !== undefined,
    );
    conflictedBooks.delete(name);

    removePendingEntry(name, entry);

    if (hasNewerConflictEdit) {
        const remainingQueue = getPendingQueue(name);
        const remainingCoversConflict = Boolean(
            remainingQueue?.some((item) => (item.capturedConflictVersion ?? 0) >= currentConflict.localVersion),
        );
        if (!remainingCoversConflict) {
            const followUpData = structuredClone(currentConflict.localData);
            enqueuePendingEntry(name, {
                data: followUpData,
                revision: ++revision,
                queueSeq: ++queueSequence,
                force: false,
                capturedConflictVersion: currentConflict.localVersion,
                mode: 'full',
                upsertKeys: new Set(),
                deleteUids: new Map(),
                syncOriginalDataOnDelete: false,
                inFlight: false,
                snapshotFrozen: true,
            });
            setWorldInfoCacheEntry(name, structuredClone(followUpData), { owned: true });
            saveDebounced();
        }
    }

    if (pendingQueues.has(name) || conflictedBooks.has(name)) {
        committedDocs.set(name, committedSnapshot);
    } else {
        setWorldInfoCacheEntry(name, committedSnapshot, { owned: true });
        committedDocs.delete(name);
        evictCleanWorldInfoCacheIfNeeded();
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
    // Normalize `names` once so one-shot iterables (generators, Map.keys(), etc.) are never
    // exhausted before `collectConflictedTargets` inspects the same target set.
    const normalizedNames = names === null
        ? null
        : [...new Set(Array.from(names, (rawName) => String(rawName ?? '')).filter(Boolean))];
    const dirtyTargets = normalizedNames === null
        ? [...pendingQueues.keys()]
        : normalizedNames;
    for (const name of dirtyTargets) {
        const targetQueueSeq = getTailPending(name)?.queueSeq;
        if (targetQueueSeq === undefined) continue;
        try {
            while (true) {
                const step = await enqueueWrite(async () => {
                    const entry = getHeadPending(name);
                    if (!entry || entry.queueSeq > targetQueueSeq) {
                        return { done: true, data: undefined };
                    }
                    if (conflictedBooks.has(name) && !entry.force) {
                        const conflict = conflictedBooks.get(name);
                        const latestNonForce = getLatestNonForcePending(name);
                        if (conflict && latestNonForce?.data !== undefined) {
                            conflict.localData = structuredClone(latestNonForce.data);
                            conflict.localVersion = (conflict.localVersion ?? 0) + 1;
                        }
                        dropNonForcePendingEntries(name);
                        return { done: false, data: undefined };
                    }
                    const data = await persist(name, entry);
                    return { done: false, data };
                });
                if (step.done) break;
                // Observers can save again; do not hold the write queue while awaiting them.
                if (step.data !== undefined) await eventSource.emit(event_types.WORLDINFO_UPDATED, name, step.data);
            }
        } catch (error) {
            failedBooks.add(name);
            failures.push(error);
        }
    }

    if (!skipConflicted) {
        for (const conflict of collectConflictedTargets(normalizedNames)) {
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

async function queueWorldInfoMutation(name, data, mutation, immediately = false, options = {}) {
    name = String(name ?? '');
    if (name === '' || !data) return;

    const force = Boolean(options?.force);
    const explicitExpectedRevision = Number.isSafeInteger(options?.expectedRevision)
        ? options.expectedRevision
        : undefined;

    reads.delete(name);
    ensureCommittedDocBaseline(name);
    setWorldInfoCacheEntry(name, data);

    const existingConflict = conflictedBooks.get(name);
    if (existingConflict && !force) {
        // Keep the user's latest local edits safe without re-entering the 409 retry livelock.
        existingConflict.localData = structuredClone(data);
        existingConflict.localVersion = (existingConflict.localVersion ?? 0) + 1;
        dropNonForcePendingEntries(name);
        if (immediately) {
            notifyWorldInfoConflict(existingConflict, { phase: 'blocked', reason: 'worldinfo_immediate_save' });
            reportSaveError(existingConflict.error);
            throw existingConflict.error;
        }
        return;
    }

    if (force) {
        // A forced full-document overwrite supersedes any queued (non-in-flight) non-force edits.
        dropNonForcePendingEntries(name, { preserveInFlight: true });
    }

    const capturedConflictVersion = Number.isSafeInteger(options?.capturedConflictVersion)
        ? options.capturedConflictVersion
        : (existingConflict?.localVersion ?? 0);
    const tail = getTailPending(name);
    const canCoalesce = Boolean(
        tail
        && !tail.inFlight
        && !tail.force
        && !force
        && (explicitExpectedRevision === undefined || tail.expectedRevision === explicitExpectedRevision),
    );

    if (canCoalesce) {
        const promoteToFull = mutation.kind === 'full' || tail.mode === 'full';
        if (promoteToFull) {
            tail.mode = 'full';
            tail.upsertKeys.clear();
            tail.deleteUids.clear();
            tail.upsertSnapshots?.clear();
            tail.originalDataSnapshots?.clear();
            tail.fallbackBaseData = undefined;
            tail.syncOriginalDataOnDelete = false;
        } else {
            for (const key of mutation.upsertKeys ?? []) {
                tail.deleteUids.delete(key);
                tail.upsertKeys.add(key);
            }
            for (const [key, uid] of mutation.deleteUids ?? []) {
                tail.upsertKeys.delete(key);
                tail.upsertSnapshots?.delete(key);
                tail.originalDataSnapshots?.delete(key);
                tail.deleteUids.set(key, uid);
            }
            if (mutation.syncOriginalDataOnDelete) {
                tail.syncOriginalDataOnDelete = true;
            }
            captureIncrementalEntrySnapshots(tail, data, mutation.upsertKeys);
        }
        const shouldFreeze = promoteToFull || Number.isSafeInteger(tail.expectedRevision);
        tail.data = shouldFreeze ? structuredClone(data) : data;
        tail.snapshotFrozen = shouldFreeze;
        tail.revision = ++revision;
        tail.capturedConflictVersion = Math.max(tail.capturedConflictVersion ?? 0, capturedConflictVersion);
    } else {
        if (tail) {
            freezePendingSnapshot(tail);
        }
        const mode = (force || mutation.kind === 'full') ? 'full' : 'incremental';
        const upsertKeys = new Set();
        const deleteUids = new Map();
        const upsertSnapshots = new Map();
        const originalDataSnapshots = new Map();
        let syncOriginalDataOnDelete = false;
        if (mode === 'incremental') {
            for (const key of mutation.upsertKeys ?? []) {
                deleteUids.delete(key);
                upsertKeys.add(key);
            }
            for (const [key, uid] of mutation.deleteUids ?? []) {
                upsertKeys.delete(key);
                deleteUids.set(key, uid);
            }
            if (mutation.syncOriginalDataOnDelete) {
                syncOriginalDataOnDelete = true;
            }
        }
        const shouldFreeze = mode === 'full' || explicitExpectedRevision !== undefined;
        const fallbackBaseData = (mode === 'incremental' && !committedDocs.has(name))
            ? structuredClone(data)
            : undefined;
        const entry = {
            data: shouldFreeze ? structuredClone(data) : data,
            fallbackBaseData,
            revision: ++revision,
            queueSeq: ++queueSequence,
            force,
            capturedConflictVersion,
            mode,
            upsertKeys,
            deleteUids,
            upsertSnapshots,
            originalDataSnapshots,
            syncOriginalDataOnDelete,
            inFlight: false,
            snapshotFrozen: shouldFreeze,
        };
        if (mode === 'incremental') {
            captureIncrementalEntrySnapshots(entry, data, mutation.upsertKeys);
        }
        if (explicitExpectedRevision !== undefined) {
            entry.expectedRevision = explicitExpectedRevision;
        }
        enqueuePendingEntry(name, entry);
    }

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

export async function saveWorldInfo(name, data, immediately = false, options = {}) {
    return queueWorldInfoMutation(name, data, { kind: 'full' }, immediately, options);
}

export async function saveWorldInfoEntry(name, data, uid, immediately = false, options = {}) {
    name = String(name ?? '');
    if (name === '' || !data) return;
    if (options?.force) {
        return saveWorldInfo(name, data, immediately, options);
    }
    const key = String(uid ?? '');
    if (key === '' || !data.entries || !Object.hasOwn(data.entries, key)) {
        return saveWorldInfo(name, data, immediately, options);
    }
    return queueWorldInfoMutation(
        name,
        data,
        { kind: 'incremental', upsertKeys: [key] },
        immediately,
        options,
    );
}

export async function saveWorldInfoEntries(name, data, uids, immediately = false, options = {}) {
    name = String(name ?? '');
    if (name === '' || !data) return;
    if (options?.force) {
        return saveWorldInfo(name, data, immediately, options);
    }
    const keys = [];
    const seen = new Set();
    for (const rawUid of uids ?? []) {
        const key = String(rawUid ?? '');
        if (key !== '' && !seen.has(key)) {
            seen.add(key);
            keys.push(key);
        }
    }
    if (keys.length === 0) return;
    if (!data.entries || keys.some((key) => !Object.hasOwn(data.entries, key))) {
        return saveWorldInfo(name, data, immediately, options);
    }
    return queueWorldInfoMutation(
        name,
        data,
        { kind: 'incremental', upsertKeys: keys },
        immediately,
        options,
    );
}

export async function deleteWorldInfoEntryMutation(name, data, uid, immediately = false, options = {}) {
    name = String(name ?? '');
    if (name === '' || !data) return;
    if (options?.force) {
        return saveWorldInfo(name, data, immediately, options);
    }
    const key = String(uid ?? '');
    const numericUid = Number(uid);
    if (key === '' || !Number.isSafeInteger(numericUid)) {
        return saveWorldInfo(name, data, immediately, options);
    }
    const syncOriginalData = options?.syncOriginalData ?? true;
    return queueWorldInfoMutation(
        name,
        data,
        {
            kind: 'incremental',
            deleteUids: [[key, numericUid]],
            syncOriginalDataOnDelete: Boolean(syncOriginalData),
        },
        immediately,
        options,
    );
}

/** Discard the working document, pending edits, and any paused conflict state. */
export function discardWorldInfoDocument(name) {
    name = String(name ?? '');
    pendingQueues.delete(name);
    reads.delete(name);
    deleteWorldInfoCacheEntry(name);
    committedDocs.delete(name);
    conflictedBooks.delete(name);
    clearTrackedWorldInfoRevision(name);
}

/**
 * Reconciles first-party World Info caches, conflict state, and tracked revision after an
 * external or compatibility-route write (`/api/worldinfo/{edit,delete,import}`).
 * Pass a non-negative safe integer `nextRevision` to advance the tracked revision, or omit it
 * (e.g. after delete or revision-less import) to clear the tracked revision.
 */
export function reconcileExternalWorldInfoWrite(bookName, nextRevision = undefined) {
    const name = String(bookName ?? '');
    if (name === '') return;
    pendingQueues.delete(name);
    reads.delete(name);
    deleteWorldInfoCacheEntry(name);
    committedDocs.delete(name);
    conflictedBooks.delete(name);
    if (typeof nextRevision === 'number' && Number.isSafeInteger(nextRevision) && nextRevision >= 0) {
        recordWorldInfoRevision(name, nextRevision);
    } else {
        clearTrackedWorldInfoRevision(name);
    }
}

registerWorldInfoExternalWriteReconciler(reconcileExternalWorldInfoWrite);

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
    const latestPending = getTailPending(name);
    const capturedConflictVersion = conflict?.localVersion ?? 0;
    const conflictHasNewerEdit = Boolean(
        conflict
        && conflict.localData !== undefined
        && conflict.localVersion > (latestPending?.capturedConflictVersion ?? 0),
    );
    const localDocument = dataOverride
        ?? (conflictHasNewerEdit
            ? structuredClone(conflict.localData)
            : (latestPending?.data !== undefined ? structuredClone(latestPending.data) : undefined))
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
                const latestPending = getTailPending(name);
                const existingConflict = conflictedBooks.get(name);
                const localCopy = latestPending?.data !== undefined
                    ? structuredClone(latestPending.data)
                    : (worldInfoCache.has(name)
                        ? worldInfoCache.get(name)
                        : (existingConflict?.localData !== undefined
                            ? structuredClone(existingConflict.localData)
                            : undefined));
                const queue = getPendingQueue(name);
                const forceEntries = queue ? queue.filter((item) => item.force) : [];
                dropNonForcePendingEntries(name);
                const nextLocalVersion = (existingConflict?.localVersion ?? 0) + 1;
                for (const forceItem of forceEntries) {
                    forceItem.capturedConflictVersion = nextLocalVersion;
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
    if (!pendingQueues.size) return Promise.resolve();
    return flushWorldInfoSaves(reason, null, { skipConflicted: true }).catch(reportSaveError);
});
