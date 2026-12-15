// @ts-check

import { commitBytes } from '../files/byte-commit.js';
import { textFragmentsToByteChunks } from '../../kernel/utf8.js';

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
 * @param {(command: any, args?: any, options?: any) => Promise<any>} invokeFn
 * @param {string} name
 */
export async function readWorldInfoDocument(invokeFn, name) {
    const bytes = await readWorldInfoBytes(invokeFn, name);
    return JSON.parse(utf8Decoder.decode(bytes));
}

/**
 * @param {(command: any, args?: any, options?: any) => Promise<any>} invokeTransport
 * @param {string} text
 */
export function commitWorldInfoText(invokeTransport, text) {
    return commitBytes({
        begin: () => invokeTransport('begin_world_info_commit'),
        frames: (/** @type {number} */ maxBytes) => textFragmentsToByteChunks([text], maxBytes),
        append: (/** @type {unknown} */ data, /** @type {unknown} */ options) =>
            invokeTransport('append_world_info_commit_chunk', data, options),
        finish: (/** @type {string} */ sessionId, /** @type {number} */ expectedSize) =>
            invokeTransport('finish_world_info_commit', { sessionId, expectedSize }),
        abort: (/** @type {string} */ sessionId) => invokeTransport('abort_world_info_commit', { sessionId }),
    });
}

/**
 * @param {(command: any, args?: any, options?: any) => Promise<any>} invokeFn
 * @param {string} name
 */
export function deleteWorldInfoByName(invokeFn, name) {
    return invokeFn('delete_world_info', { dto: { name } });
}
