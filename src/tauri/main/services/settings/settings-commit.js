// @ts-check

import { commitChunkedDomain } from '../files/byte-commit.js';
import { textFragmentsToByteChunks } from '../../kernel/utf8.js';

/**
 * Commit a JSON settings snapshot through the host's unified chunked byte-commit IPC protocol.
 * @param {(command: any, args?: any, options?: any) => Promise<any>} invokeTransport
 * @param {string} text
 * @param {unknown} [expectedRevision]
 */
export function commitSettingsSnapshot(invokeTransport, text, expectedRevision = null) {
    return commitChunkedDomain({
        invoke: invokeTransport,
        domain: 'settings',
        beginPayload: { expectedRevision },
        frames: (/** @type {number} */ maxBytes) => textFragmentsToByteChunks([text], maxBytes),
    });
}
