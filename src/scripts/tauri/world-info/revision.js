// @ts-check

/** @type {Map<string, number>} */
const trackedWorldInfoRevisions = new Map();

/**
 * @param {string} name
 * @returns {string}
 */
function normalizeKey(name) {
    return String(name ?? '').trim();
}

/**
 * Records the latest authoritative SQLite revision observed for a world book.
 * @param {string} name
 * @param {unknown} revision
 */
export function recordWorldInfoRevision(name, revision) {
    const key = normalizeKey(name);
    if (!key) return;
    if (typeof revision === 'number' && Number.isSafeInteger(revision) && revision >= 0) {
        trackedWorldInfoRevisions.set(key, revision);
    }
}

/**
 * Returns the latest tracked revision for a world book, if known.
 * @param {string} name
 * @returns {number | undefined}
 */
export function getTrackedWorldInfoRevision(name) {
    const key = normalizeKey(name);
    return key ? trackedWorldInfoRevisions.get(key) : undefined;
}

/** @type {((bookName: string, nextRevision?: number | null) => void) | null} */
let externalWriteReconciler = null;

/**
 * Clears the tracked revision for a world book (e.g., on discard or deletion).
 * @param {string} name
 */
export function clearTrackedWorldInfoRevision(name) {
    const key = normalizeKey(name);
    if (key) trackedWorldInfoRevisions.delete(key);
}

/**
 * Registers the first-party persistence reconciler (`world-info-persistence.js`)
 * so compatibility routes can invalidate in-memory caches and conflict state
 * without pulling browser-only modules into Node route harnesses.
 * @param {((bookName: string, nextRevision?: number | null) => void) | null} handler
 */
export function registerWorldInfoExternalWriteReconciler(handler) {
    externalWriteReconciler = typeof handler === 'function' ? handler : null;
}

/**
 * Reconciles tracked revision (and first-party caches/conflict state when mounted)
 * after an external or compatibility-route World Info write.
 * @param {string} bookName
 * @param {number | null | undefined} [nextRevision]
 */
export function notifyExternalWorldInfoWrite(bookName, nextRevision = undefined) {
    if (externalWriteReconciler) {
        externalWriteReconciler(bookName, nextRevision);
        return;
    }
    if (typeof nextRevision === 'number' && Number.isSafeInteger(nextRevision) && nextRevision >= 0) {
        recordWorldInfoRevision(bookName, nextRevision);
    } else {
        clearTrackedWorldInfoRevision(bookName);
    }
}
