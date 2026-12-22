// @ts-check
import { readByteResponse } from '../../kernel/byte-protocol.js';

/**
 * Drains a `ReadableStream<Uint8Array>` into an array of chunks.
 * @param {ReadableStream<Uint8Array>} stream
 * @returns {Promise<Uint8Array[]>}
 */
async function readStreamChunks(stream) {
    const reader = stream.getReader();
    /** @type {Uint8Array[]} */
    const chunks = [];
    try {
        while (true) {
            const { done, value } = await reader.read();
            if (done) {
                break;
            }
            if (value) {
                chunks.push(value);
            }
        }
        return chunks;
    } finally {
        reader.releaseLock();
    }
}

/**
 * Builds a `Blob` directly from stream chunks rather than `new Response(stream).blob()`,
 * avoiding Chromium's >5 MB disk-backed blob bug where write failures surface as `Failed to fetch`.
 *
 * @param {ReadableStream<Uint8Array>} stream
 * @param {string} [contentType='']
 * @returns {Promise<Blob>}
 */
export async function readStreamToBlob(stream, contentType = '') {
    const chunks = await readStreamChunks(stream);
    return new Blob(/** @type {BlobPart[]} */ (chunks), { type: contentType });
}

/**
 * Drains a `ReadableStream<Uint8Array>` into a single contiguous `ArrayBuffer`.
 *
 * @param {ReadableStream<Uint8Array>} stream
 * @returns {Promise<ArrayBuffer>}
 */
export async function readStreamToArrayBuffer(stream) {
    const chunks = await readStreamChunks(stream);
    let totalBytes = 0;
    for (const chunk of chunks) {
        totalBytes += chunk.byteLength;
    }
    const merged = new Uint8Array(totalBytes);
    let offset = 0;
    for (const chunk of chunks) {
        merged.set(chunk, offset);
        offset += chunk.byteLength;
    }
    return merged.buffer;
}

/**
 * @param {{ invoke: Function }} deps
 */
export function createByteStreamService({ invoke }) {
    if (typeof invoke !== 'function') {
        throw new Error('Tauri invoke API is unavailable');
    }

    /** @param {number} rid A host byte resource, drained with `read_bytes`. */
    function createByteStream(rid) {
        let closed = false;

        async function closeOnce() {
            if (closed) {
                return;
            }

            closed = true;
            await invoke('plugin:resources|close', { rid });
        }

        return new ReadableStream({
            async pull(controller) {
                if (closed) {
                    return;
                }

                try {
                    const bytes = readByteResponse(await invoke('read_bytes', { rid }));
                    if (closed) return;
                    if (bytes.byteLength === 0) {
                        await closeOnce();
                        controller.close();
                        return;
                    }

                    controller.enqueue(bytes);
                } catch (error) {
                    try {
                        await closeOnce();
                    } catch (closeError) {
                        throw new AggregateError([error, closeError], 'Failed to read and close resource');
                    }
                    throw error;
                }
            },
            async cancel() {
                await closeOnce();
            },
        });
    }

    /** @param {string} name */
    async function createChatBackupDownloadStream(name) {
        const rid = await invoke('open_chat_backup_download', { name });
        return createByteStream(rid);
    }

    return {
        createChatBackupDownloadStream,
        createByteStream,
    };
}
