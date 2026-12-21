// @ts-check

import { commitBytes } from '../files/byte-commit.js';
import { textFragmentsToByteChunks } from '../../kernel/utf8.js';

/**
 * Commit a JSON settings snapshot through the host's chunked byte-commit IPC protocol.
 * @param {(command: any, args?: any, options?: any) => Promise<any>} invokeTransport
 * @param {string} text
 * @param {unknown} [expectedRevision]
 */
export function commitSettingsSnapshot(invokeTransport, text, expectedRevision = null) {
    return commitBytes({
        begin: () => invokeTransport('begin_settings_commit', { expectedRevision }),
        frames: (/** @type {number} */ maxBytes) => textFragmentsToByteChunks([text], maxBytes),
        append: (/** @type {unknown} */ data, /** @type {unknown} */ options) =>
            invokeTransport('append_settings_commit_chunk', data, options),
        finish: (/** @type {string} */ sessionId, /** @type {number} */ expectedSize) =>
            invokeTransport('finish_settings_commit', { sessionId, expectedSize }),
        abort: (/** @type {string} */ sessionId) => invokeTransport('abort_settings_commit', { sessionId }),
    });
}
