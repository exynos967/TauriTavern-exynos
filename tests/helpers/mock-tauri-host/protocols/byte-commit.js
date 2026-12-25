import { BYTE_HEADERS } from '/tauri/main/kernel/byte-protocol.js';
import { decodeBase64ToBytes } from '/tauri/main/binary-utils.js';

export function readByteBody(body, { headers }) {
    return headers[BYTE_HEADERS.encoding] === 'base64' ? decodeBase64ToBytes(body.data) : body;
}

export function readHeaderArgs({ headers }) {
    return JSON.parse(decodeURIComponent(headers[BYTE_HEADERS.args]));
}

export function createByteCommits() {
    const maxFrameBytes = 1024 * 1024;
    const sessions = new Map();
    function get(id) {
        const value = sessions.get(id);
        if (!value) throw { NotFound: `Unknown byte commit: ${id}` };
        return value;
    }
    return {
        begin(metadata) {
            const sessionId = crypto.randomUUID();
            sessions.set(sessionId, { metadata: structuredClone(metadata), size: 0, chunks: [] });
            return { sessionId, maxFrameBytes };
        },
        append(body, { headers }) {
            const value = get(headers[BYTE_HEADERS.sessionId]);
            const bytes = readByteBody(body, { headers });
            if (Number(headers[BYTE_HEADERS.offset]) !== value.size || bytes.byteLength > maxFrameBytes) {
                throw { BadRequest: 'Invalid byte commit chunk' };
            }
            value.chunks.push(bytes.slice());
            value.size += bytes.byteLength;
            return value.size;
        },
        finish({ sessionId, expectedSize }) {
            const value = get(sessionId);
            sessions.delete(sessionId);
            if (value.size !== expectedSize) throw { BadRequest: 'Byte commit size mismatch' };
            const bytes = new Uint8Array(value.size);
            let offset = 0;
            for (const chunk of value.chunks) { bytes.set(chunk, offset); offset += chunk.byteLength; }
            return { metadata: value.metadata, text: new TextDecoder().decode(bytes) };
        },
        abort({ sessionId }) { sessions.delete(sessionId); },
    };
}
