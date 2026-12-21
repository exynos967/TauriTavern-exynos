// @ts-check

import { decodeBase64ToBytes, encodeBytesToBase64 } from '../binary-utils.js';
import { streamResponse } from '../http-utils.js';
import { textFragmentsToByteChunks } from '../kernel/utf8.js';
import { commitBytes } from '../services/files/byte-commit.js';
import { createByteStreamService } from '../services/files/byte-stream-service.js';
import { requireNonEmptyString } from './api-helpers.js';

/**
 * @typedef {{ namespace: string; table?: string }} StoreTableOptions
 * @typedef {{ namespace: string; key: string; table?: string }} StoreEntryOptions
 * @typedef {{ namespace: string; key: string; value: unknown; table?: string }} StoreJsonWriteOptions
 * @typedef {{ namespace: string; key: string; newKey: string; table?: string }} StoreRenameKeyOptions
 * @typedef {{ namespace: string; key: string; table?: string; data: Blob | ArrayBuffer | ArrayBufferView | string }} StoreBlobWriteOptions
 * @typedef {{ namespace: string; key: string; table?: string | undefined }} NormalizedStoreEntry
 */

/** @param {StoreTableOptions} options */
function tableOptions(options) {
    return {
        namespace: requireNonEmptyString(options?.namespace, 'namespace'),
        table: typeof options?.table === 'string' ? options.table.trim() || undefined : undefined,
    };
}

/** @param {StoreEntryOptions} options */
function entryOptions(options) {
    return { ...tableOptions(options), key: requireNonEmptyString(options?.key, 'key') };
}

/** @param {NormalizedStoreEntry} entry */
function entryLabel(entry) {
    return `${entry.namespace}:${entry.table ?? 'main'}/${entry.key}`;
}

/**
 * @param {ArrayBufferView} view
 * @returns {Uint8Array<ArrayBuffer>}
 */
function toBlobBytes(view) {
    if (view.buffer instanceof ArrayBuffer) {
        return new Uint8Array(view.buffer, view.byteOffset, view.byteLength);
    }
    const copy = new Uint8Array(view.byteLength);
    copy.set(new Uint8Array(view.buffer, view.byteOffset, view.byteLength));
    return copy;
}

/** @param {Blob} blob @param {number} maxBytes */
async function* blobFrames(blob, maxBytes) {
    for (let offset = 0; offset < blob.size; offset += maxBytes) {
        yield new Uint8Array(await blob.slice(offset, offset + maxBytes).arrayBuffer());
    }
}

/** @param {ReadableStream<Uint8Array>} stream */
async function readJson(stream) {
    const decoder = /** @type {ReadableWritablePair<string, Uint8Array>} */ (
        /** @type {unknown} */ (new TextDecoderStream('utf-8', { fatal: true }))
    );
    const reader = stream.pipeThrough(decoder).getReader();
    let text = '';
    try {
        for (;;) {
            const { done, value } = await reader.read();
            if (done) break;
            text += value;
        }
    } finally {
        reader.releaseLock();
    }
    return JSON.parse(text);
}

/** @param {Pick<import('../context/types.js').TauriMainContext, 'safeInvoke' | 'invokeTransport'>} deps */
function createExtensionStoreApi({ safeInvoke, invokeTransport }) {
    const { createByteStream } = createByteStreamService({ invoke: invokeTransport });

    /**
     * @param {NormalizedStoreEntry} entry
     * @param {'json' | 'blob'} kind
     */
    async function openEntry(entry, kind) {
        const opened = await invokeTransport('open_extension_store_entry', { ...entry, kind });
        if (opened === null) return null;
        return { stream: createByteStream(opened.readerId), mimeType: opened.mimeType };
    }

    /**
     * @param {NormalizedStoreEntry} entry
     * @param {'setJson' | 'updateJson' | 'setBlob'} operation
     * @param {(maxBytes: number) => Iterable<Uint8Array> | AsyncIterable<Uint8Array>} frames
     */
    function commit(entry, operation, frames) {
        return commitBytes({
            begin: () => invokeTransport('begin_extension_store_commit', { ...entry, operation }),
            frames,
            /**
             * @param {Uint8Array | { data: string }} body
             * @param {{ headers: Record<string, string> }} options
             */
            append: (body, options) => invokeTransport(
                'append_extension_store_commit_chunk', body, options,
            ),
            /**
             * @param {string} sessionId
             * @param {number} expectedSize
             */
            finish: (sessionId, expectedSize) => invokeTransport('finish_extension_store_commit', {
                sessionId,
                expectedSize,
            }),
            /** @param {string} sessionId */
            abort: sessionId => invokeTransport('abort_extension_store_commit', { sessionId }),
        });
    }

    /** @param {StoreEntryOptions} options */
    async function tryGetJson(options) {
        const entry = entryOptions(options);
        const opened = await openEntry(entry, 'json');
        if (opened === null) return { found: false };
        try {
            return { found: true, value: await readJson(opened.stream) };
        } catch (error) {
            const message = error instanceof Error ? error.message : String(error);
            throw new Error(`Failed to read extension store JSON ${entryLabel(entry)}: ${message}`, {
                cause: error,
            });
        }
    }

    /** @param {StoreEntryOptions} options */
    async function getJson(options) {
        const result = await tryGetJson(options);
        if (!result.found) {
            throw new Error(`Extension store entry not found: ${entryLabel(entryOptions(options))}`);
        }
        return result.value;
    }

    /**
     * @param {StoreJsonWriteOptions} options
     * @param {'setJson' | 'updateJson'} operation
     */
    function writeJson(options, operation) {
        const entry = entryOptions(options);
        // Capture before begin() yields: later caller edits belong to a later commit.
        const text = JSON.stringify(options?.value);
        if (typeof text !== 'string') throw new Error('Extension store value is not JSON serializable');
        return commit(entry, operation, maxBytes => textFragmentsToByteChunks([text], maxBytes));
    }

    /** @param {StoreJsonWriteOptions} options */
    async function setJson(options) {
        return writeJson(options, 'setJson');
    }

    /** @param {StoreJsonWriteOptions} options */
    async function updateJson(options) {
        return writeJson(options, 'updateJson');
    }

    /** @param {StoreBlobWriteOptions} options */
    async function setBlob(options) {
        const entry = entryOptions(options);
        const data = options?.data;
        /** @type {Blob} */
        let snapshot;
        if (typeof data === 'string') {
            const text = data.trim();
            const bytes = decodeBase64ToBytes(text);
            if (encodeBytesToBase64(bytes) !== text) {
                throw new Error('Invalid extension store base64 data');
            }
            snapshot = new Blob([bytes]);
        } else if (data instanceof Blob) {
            snapshot = data;
        } else if (data instanceof ArrayBuffer) {
            // Blob snapshots mutable buffers now and supplies immutable slices during upload.
            snapshot = new Blob([data]);
        } else if (ArrayBuffer.isView(data)) {
            snapshot = new Blob([toBlobBytes(data)]);
        } else {
            throw new Error('Extension store data must be a Blob, byte buffer, or base64 string');
        }
        return commit(entry, 'setBlob', maxBytes => blobFrames(snapshot, maxBytes));
    }

    /** @param {StoreEntryOptions} options */
    async function openBlob(options) {
        const entry = entryOptions(options);
        const opened = await openEntry(entry, 'blob');
        if (opened === null) throw new Error(`Extension store entry not found: ${entryLabel(entry)}`);
        return opened;
    }

    /** @param {StoreEntryOptions} options */
    async function getBlob(options) {
        const { stream, mimeType } = await openBlob(options);
        return streamResponse(stream, { headers: { 'Content-Type': mimeType } }).blob();
    }

    /** @param {StoreEntryOptions} options */
    async function getBlobStream(options) {
        return (await openBlob(options)).stream;
    }

    /** @param {StoreRenameKeyOptions} options */
    async function renameKey(options) {
        return safeInvoke('rename_extension_store_key', {
            ...entryOptions(options),
            newKey: requireNonEmptyString(options?.newKey, 'newKey'),
        });
    }

    /** @param {StoreEntryOptions} options */
    async function deleteJson(options) {
        return safeInvoke('delete_extension_store_entry', { ...entryOptions(options), kind: 'json' });
    }

    /** @param {StoreEntryOptions} options */
    async function deleteBlob(options) {
        return safeInvoke('delete_extension_store_entry', { ...entryOptions(options), kind: 'blob' });
    }

    /** @param {StoreTableOptions} options */
    async function listKeys(options) {
        return safeInvoke('list_extension_store_keys', { ...tableOptions(options), kind: 'json' });
    }

    /** @param {StoreTableOptions} options */
    async function listBlobKeys(options) {
        return safeInvoke('list_extension_store_keys', { ...tableOptions(options), kind: 'blob' });
    }

    /** @param {{ namespace: string }} options */
    async function listTables(options) {
        return safeInvoke('list_extension_store_tables', {
            namespace: requireNonEmptyString(options?.namespace, 'namespace'),
        });
    }

    /** @param {{ namespace: string; table: string }} options */
    async function deleteTable(options) {
        return safeInvoke('delete_extension_store_table', {
            namespace: requireNonEmptyString(options?.namespace, 'namespace'),
            table: requireNonEmptyString(options?.table, 'table'),
        });
    }

    return {
        getJson,
        tryGetJson,
        setJson,
        updateJson,
        updateJSON: updateJson,
        renameKey,
        updateKey: renameKey,
        deleteJson,
        listKeys,
        listTables,
        deleteTable,
        getBlob,
        getBlobStream,
        setBlob,
        deleteBlob,
        listBlobKeys,
    };
}

/**
 * @param {TauriTavernHostApi} api
 * @param {import('../context/types.js').TauriMainContext} context
 */
export function installExtensionStoreApi(api, context) {
    api.extension = { store: createExtensionStoreApi(context) };
}
