// @ts-check

import { commitBytes } from '../files/byte-commit.js';
import { createByteStreamService } from '../files/byte-stream-service.js';
import { textFragmentsToByteChunks } from '../../kernel/utf8.js';
import {
    clearTrackedWorldInfoRevision,
    recordWorldInfoRevision,
} from '../../../../scripts/tauri/world-info/revision.js';

const utf8Decoder = new TextDecoder();

/**
 * @param {unknown} bytes
 * @returns {ArrayBuffer | ArrayBufferView}
 */
export function ensureWorldInfoBytes(bytes) {
    if (!(bytes instanceof ArrayBuffer) && !ArrayBuffer.isView(bytes)) {
        throw new Error('Host returned a non-binary world info response');
    }
    return bytes;
}

/**
 * @param {(command: any, args?: any, options?: any) => Promise<any>} invokeFn
 * @param {string} name
 */
export async function readWorldInfoBytes(invokeFn, name) {
    return ensureWorldInfoBytes(await invokeFn('get_world_info', { dto: { name } }));
}

/**
 * @param {ReadableStream<Uint8Array>} stream
 * @returns {Promise<string>}
 */
async function readUtf8ByteStream(stream) {
    const reader = stream.getReader();
    const decoder = new TextDecoder();
    let text = '';
    try {
        while (true) {
            const { done, value } = await reader.read();
            if (done) {
                break;
            }
            text += decoder.decode(value, { stream: true });
        }
        text += decoder.decode();
        return text;
    } finally {
        reader.releaseLock();
    }
}

/**
 * @param {unknown} value
 * @returns {boolean}
 */
function hasUnsupportedVariant(value) {
    return typeof value === 'object' && value !== null && Object.hasOwn(value, 'Unsupported');
}

/**
 * @param {unknown} error
 * @returns {boolean}
 */
export function isUnsupportedCommandError(error) {
    let current = error;
    for (let depth = 0; depth < 5 && current !== null && current !== undefined; depth++) {
        if (hasUnsupportedVariant(current)) {
            return true;
        }
        if (typeof current === 'object' && 'cause' in current) {
            current = /** @type {{ cause?: unknown }} */ (current).cause;
        } else {
            break;
        }
    }
    return false;
}

/**
 * Reads a world info document and its authoritative SQLite revision from a single
 * atomic snapshot IPC (`open_world_info_json`), streaming the payload as binary bytes.
 *
 * When the book does not exist (`null`), explicitly records `revision = 0` and returns
 * an empty `{ entries: {} }` document. Also accepts a legacy numeric `readerId` result
 * (without revision) for host backwards compatibility.
 *
 * @param {(command: any, args?: any, options?: any) => Promise<any>} invokeFn
 * @param {string} name
 * @returns {Promise<{ document: any, revision: number | undefined }>}
 */
export async function readWorldInfoDocumentWithRevision(invokeFn, name) {
    let opened;
    try {
        opened = await invokeFn('open_world_info_json', { dto: { name } });
    } catch (error) {
        if (isUnsupportedCommandError(error)) {
            const bytes = await readWorldInfoBytes(invokeFn, name);
            const document = JSON.parse(utf8Decoder.decode(bytes));
            clearTrackedWorldInfoRevision(name);
            return { document, revision: undefined };
        }
        throw error;
    }

    if (opened === null || opened === undefined) {
        recordWorldInfoRevision(name, 0);
        return { document: { entries: {} }, revision: 0 };
    }

    const isObject = typeof opened === 'object' && opened !== null;
    const rid = isObject ? /** @type {{ readerId?: unknown }} */ (opened).readerId : opened;
    if (typeof rid !== 'number' || !Number.isSafeInteger(rid)) {
        throw new Error('Host returned an invalid world info reader handle');
    }

    const rawRevision = isObject ? /** @type {{ revision?: unknown }} */ (opened).revision : undefined;
    const revision = typeof rawRevision === 'number' && Number.isSafeInteger(rawRevision) && rawRevision >= 0
        ? rawRevision
        : undefined;

    const { createByteStream } = createByteStreamService({ invoke: invokeFn });
    const text = await readUtf8ByteStream(createByteStream(rid));
    const document = JSON.parse(text);

    if (revision !== undefined) {
        recordWorldInfoRevision(name, revision);
    } else {
        clearTrackedWorldInfoRevision(name);
    }
    return { document, revision };
}

/**
 * @param {(command: any, args?: any, options?: any) => Promise<any>} invokeFn
 * @param {string} name
 */
export async function readWorldInfoDocument(invokeFn, name) {
    const { document } = await readWorldInfoDocumentWithRevision(invokeFn, name);
    return document;
}

/**
 * @param {(command: any, args?: any, options?: any) => Promise<any>} invokeTransport
 * @param {string} text
 * @param {{ expectedRevision?: number }} [options]
 */
export function commitWorldInfoText(invokeTransport, text, options = {}) {
    const expectedRevision = options?.expectedRevision;
    const hasExpectedRevision = typeof expectedRevision === 'number' && Number.isSafeInteger(expectedRevision);
    return commitBytes({
        begin: () => hasExpectedRevision
            ? invokeTransport('begin_world_info_commit', { expectedRevision })
            : invokeTransport('begin_world_info_commit'),
        frames: (/** @type {number} */ maxBytes) => textFragmentsToByteChunks([text], maxBytes),
        append: (/** @type {unknown} */ data, /** @type {unknown} */ opts) =>
            invokeTransport('append_world_info_commit_chunk', data, opts),
        finish: (/** @type {string} */ sessionId, /** @type {number} */ expectedSize) =>
            invokeTransport('finish_world_info_commit', { sessionId, expectedSize }),
        abort: (/** @type {string} */ sessionId) => invokeTransport('abort_world_info_commit', { sessionId }),
    });
}

/**
 * @param {(command: any, args?: any, options?: any) => Promise<any>} invokeFn
 * @param {string} name
 * @param {{ expectedRevision?: number }} [options]
 */
export function deleteWorldInfoByName(invokeFn, name, options = {}) {
    const expectedRevision = options?.expectedRevision;
    const hasExpectedRevision = typeof expectedRevision === 'number' && Number.isSafeInteger(expectedRevision);
    const dto = hasExpectedRevision ? { name, expectedRevision } : { name };
    return invokeFn('delete_world_info', { dto });
}

/**
 * Incrementally upserts one or more raw SillyTavern WorldInfo entries via
 * `world_info_engine_handle` (`upsert_raw_entries`), enforcing optional optimistic
 * locking (`expectedRevision`) and atomically patching `originalData.entries` when supplied.
 *
 * @param {(command: any, args?: any, options?: any) => Promise<any>} invokeFn
 * @param {string} bookName
 * @param {Array<{ entryKey: string, rawEntry: Record<string, unknown> }>} entries
 * @param {{ expectedRevision?: number, originalDataEntries?: Record<string, unknown> }} [options]
 * @returns {Promise<{ entries: any[], revision: number }>}
 */
export function upsertWorldInfoRawEntries(invokeFn, bookName, entries, options = {}) {
    /** @type {Record<string, unknown>} */
    const request = {
        action: 'upsert_raw_entries',
        bookName,
        entries,
    };
    const expectedRevision = options?.expectedRevision;
    if (typeof expectedRevision === 'number' && Number.isSafeInteger(expectedRevision)) {
        request.expectedRevision = expectedRevision;
    }
    const originalDataEntries = options?.originalDataEntries;
    if (
        originalDataEntries
        && typeof originalDataEntries === 'object'
        && !Array.isArray(originalDataEntries)
        && Object.keys(originalDataEntries).length > 0
    ) {
        request.originalDataEntries = originalDataEntries;
    }
    return invokeFn('world_info_engine_handle', { request });
}

/**
 * Incrementally deletes one or more WorldInfo entries by UID via
 * `world_info_engine_handle` (`delete_entries`), validating optional `expectedRevision`
 * and optionally pruning matching entries from `book_meta_raw.originalData.entries`.
 *
 * @param {(command: any, args?: any, options?: any) => Promise<any>} invokeFn
 * @param {string} bookName
 * @param {number[]} uids
 * @param {{ expectedRevision?: number, syncOriginalData?: boolean }} [options]
 * @returns {Promise<{ deleted: number, revision: number }>}
 */
export function deleteWorldInfoEntries(invokeFn, bookName, uids, options = {}) {
    /** @type {Record<string, unknown>} */
    const request = {
        action: 'delete_entries',
        bookName,
        uids,
    };
    const expectedRevision = options?.expectedRevision;
    if (typeof expectedRevision === 'number' && Number.isSafeInteger(expectedRevision)) {
        request.expectedRevision = expectedRevision;
    }
    if (typeof options?.syncOriginalData === 'boolean') {
        request.syncOriginalData = options.syncOriginalData;
    }
    return invokeFn('world_info_engine_handle', { request });
}
