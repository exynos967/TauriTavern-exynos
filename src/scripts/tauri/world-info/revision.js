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

/**
 * Clears the tracked revision for a world book (e.g., on discard or deletion).
 * @param {string} name
 */
export function clearTrackedWorldInfoRevision(name) {
    const key = normalizeKey(name);
    if (key) trackedWorldInfoRevisions.delete(key);
}
