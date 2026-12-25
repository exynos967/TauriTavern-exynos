// @ts-check

import { decodeBase64ToBytes, encodeBytesToBase64 } from '../binary-utils.js';
import { createConcurrencyLimiter } from '../kernel/concurrency-limiter.js';
import { blobFrames } from '../services/files/blob-frames.js';
import { commitChunkedDomain } from '../services/files/byte-commit.js';
import { createByteStreamService, readStreamToBlob } from '../services/files/byte-stream-service.js';
import { encodeIpcByteBody, encodeIpcHeaderArgs } from '../services/files/ipc-byte-body.js';
import { requireNonEmptyString } from './api-helpers.js';

// The smallest frame budget of any platform.
const SINGLE_CALL_BYTES = 256 * 1024;
// Bounds the content held in flight.
const MAX_CONCURRENT_WRITES = 8;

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

/** @param {unknown} data @returns {Blob | Uint8Array} */
function captureContent(data) {
    if (data instanceof Blob) return data;
    if (data instanceof ArrayBuffer) {
        // Always copy: the caller may edit its buffer while the write waits.
        return new Uint8Array(new Uint8Array(data));
    }
    if (ArrayBuffer.isView(data)) {
        // Always copy: the caller may edit its buffer while the write waits.
        return new Uint8Array(new Uint8Array(data.buffer, data.byteOffset, data.byteLength));
    }
    if (typeof data === 'string') {
        const text = data.trim();
        const bytes = decodeBase64ToBytes(text);
        if (encodeBytesToBase64(bytes) !== text) {
            throw new Error('Invalid extension store base64 data');
        }
        return bytes;
    }
    throw new Error('Extension store data must be a Blob, byte buffer, or base64 string');
}

/** @param {Blob | Uint8Array} content */
function contentSize(content) {
    return content instanceof Blob ? content.size : content.byteLength;
}

/** @param {Blob | Uint8Array} content */
async function readContent(content) {
    return content instanceof Blob ? new Uint8Array(await content.arrayBuffer()) : content;
}

/** @param {Uint8Array} bytes @param {number} maxBytes */
function* byteFrames(bytes, maxBytes) {
    for (let offset = 0; offset < bytes.byteLength; offset += maxBytes) {
        yield bytes.subarray(offset, offset + maxBytes);
    }
}

/** @param {Blob | Uint8Array} content @param {number} maxBytes */
function contentFrames(content, maxBytes) {
    return content instanceof Blob ? blobFrames(content, maxBytes) : byteFrames(content, maxBytes);
}

/**
 * @param {NormalizedStoreEntry} entry
 * @param {'setJson' | 'updateJson' | 'setBlob'} operation
 */
function entryMetadata(entry, operation) {
    return {
        namespace: entry.namespace,
        key: entry.key,
        ...(entry.table != null ? { table: entry.table } : {}),
        operation,
    };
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
    const writes = createConcurrencyLimiter(MAX_CONCURRENT_WRITES);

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
     * @param {Blob | Uint8Array} content
     */
    async function writeAtOnce(entry, operation, content) {
        const { body, headers } = encodeIpcByteBody(await readContent(content));
        await invokeTransport('write_extension_store_entry', body, {
            headers: { ...headers, ...encodeIpcHeaderArgs(entryMetadata(entry, operation)) },
        });
    }

    /**
     * @param {NormalizedStoreEntry} entry
     * @param {'setJson' | 'updateJson' | 'setBlob'} operation
     * @param {Blob | Uint8Array} content
     */
    function writeInFrames(entry, operation, content) {
        return commitChunkedDomain({
            invoke: invokeTransport,
            domain: 'extension_store',
            beginPayload: entryMetadata(entry, operation),
            frames: maxBytes => contentFrames(content, maxBytes),
        });
    }

    /**
     * @param {NormalizedStoreEntry} entry
     * @param {'setJson' | 'updateJson' | 'setBlob'} operation
     * @param {Blob | Uint8Array} content
     */
    function write(entry, operation, content) {
        const send = contentSize(content) <= SINGLE_CALL_BYTES ? writeAtOnce : writeInFrames;
        return writes.run(() => send(entry, operation, content));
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
        const text = JSON.stringify(options?.value);
        if (typeof text !== 'string') throw new Error('Extension store value is not JSON serializable');
        return write(entry, operation, new TextEncoder().encode(text));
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
        return write(entryOptions(options), 'setBlob', captureContent(options?.data));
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
        return readStreamToBlob(stream, mimeType ?? '');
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
