function decodeFrames(frames) {
    const decoder = new TextDecoder();
    return frames.map(frame => decoder.decode(frame, { stream: true })).join('') + decoder.decode();
}

function readCommitDomainHeader(options) {
    const headers = options?.headers;
    if (!headers || typeof headers !== 'object') {
        return '';
    }
    if (typeof headers['commit-domain'] === 'string') {
        return headers['commit-domain'];
    }
    for (const [key, value] of Object.entries(headers)) {
        if (key.toLowerCase() === 'commit-domain' && typeof value === 'string') {
            return value;
        }
    }
    return '';
}

/**
 * Create invoke handlers for a unified `chunked_commit` session scoped to a single
 * commit `domain` (`chat`, `settings`, `world_info`, `extension_store`).
 * Calls for other domains are forwarded to `fallback` when provided.
 */
export function createByteCommitHandlers(domain, onFinish) {
    const sessions = new Map();
    let nextId = 1;

    function forwardOrThrow(command, args, options, fallback, actualDomain) {
        if (typeof fallback === 'function') {
            return fallback(command, args, options);
        }
        throw new Error(`Unexpected ${command} domain: expected ${domain}, got ${actualDomain || '(missing)'}`);
    }

    return {
        begin_chunked_commit: (args, options, fallback) => {
            const req = args?.request ?? {};
            if (req.domain !== domain) {
                return forwardOrThrow('begin_chunked_commit', args, options, fallback, req.domain);
            }
            const sessionId = `${domain}-${nextId++}`;
            sessions.set(sessionId, { metadata: req, frames: [] });
            return { sessionId, maxFrameBytes: 1024 * 1024 };
        },
        append_chunked_commit_chunk: (data, options, fallback) => {
            const headerDomain = readCommitDomainHeader(options);
            if (headerDomain !== domain) {
                return forwardOrThrow('append_chunked_commit_chunk', data, options, fallback, headerDomain);
            }
            const sessionId = options?.headers?.['session-id'];
            const session = sessions.get(sessionId);
            if (!session) throw new Error(`Unknown ${domain} commit session: ${sessionId}`);
            const bytes = data instanceof Uint8Array ? data : new Uint8Array(data);
            session.frames.push(bytes);
            return session.frames.reduce((sum, frame) => sum + frame.byteLength, 0);
        },
        finish_chunked_commit: (args, options, fallback) => {
            const req = args?.request ?? {};
            if (req.domain !== domain) {
                return forwardOrThrow('finish_chunked_commit', args, options, fallback, req.domain);
            }
            const session = sessions.get(req.sessionId);
            sessions.delete(req.sessionId);
            return onFinish({ metadata: session?.metadata ?? {}, text: decodeFrames(session?.frames ?? []) });
        },
        abort_chunked_commit: (args, options, fallback) => {
            const req = args?.request ?? {};
            if (req.domain !== domain) {
                return forwardOrThrow('abort_chunked_commit', args, options, fallback, req.domain);
            }
            sessions.delete(req.sessionId);
        },
    };
}

/**
 * Create invoke handlers for `open_world_info_json` + `read_bytes` + `plugin:resources|close`.
 *
 * `onOpen({ dto })` may return:
 * - `null` / `undefined` (book does not exist -> revision 0)
 * - `Uint8Array` / `ArrayBuffer` (bytes with optional revision omitted, or default `chunkBytes`)
 * - `{ bytes, revision?, chunkBytes? }`
 */
export function createWorldInfoOpenHandlers(onOpen, { chunkBytes = 4 * 1024 * 1024 } = {}) {
    const readers = new Map();
    let nextRid = 100_000;

    return {
        open_world_info_json: async (args) => {
            const opened = await onOpen(args);
            if (opened === null || opened === undefined) {
                return null;
            }
            const isRawBytes = opened instanceof ArrayBuffer || ArrayBuffer.isView(opened);
            const rawBytes = isRawBytes ? opened : opened.bytes;
            const bytes = rawBytes instanceof Uint8Array
                ? rawBytes
                : (rawBytes instanceof ArrayBuffer
                    ? new Uint8Array(rawBytes)
                    : new Uint8Array(rawBytes.buffer, rawBytes.byteOffset, rawBytes.byteLength));
            const step = (!isRawBytes && Number.isSafeInteger(opened.chunkBytes) && opened.chunkBytes > 0)
                ? opened.chunkBytes
                : chunkBytes;
            const rid = ++nextRid;
            readers.set(rid, { bytes, offset: 0, chunkBytes: step });
            if (!isRawBytes && Number.isSafeInteger(opened.revision)) {
                return { readerId: rid, revision: opened.revision };
            }
            return { readerId: rid };
        },
        read_bytes: (args, options, fallback, targetWindow) => {
            const state = readers.get(args?.rid);
            if (!state) return fallback('read_bytes', args, options);
            const slice = state.bytes.slice(state.offset, state.offset + state.chunkBytes);
            state.offset += slice.byteLength;
            const RealmUint8Array = targetWindow?.Uint8Array ?? Uint8Array;
            const out = new RealmUint8Array(slice.byteLength);
            out.set(slice);
            return out;
        },
        'plugin:resources|close': (args, options, fallback) => {
            if (!readers.has(args?.rid)) return fallback('plugin:resources|close', args, options);
            readers.delete(args.rid);
        },
    };
}

/**
 * Intercept selected Tauri IPC commands on `targetWindow.__TAURI_INTERNALS__.invoke`
 * while forwarding all other commands to the existing invoke transport.
 */
export function stubWindowInvoke(targetWindow, handlers) {
    const previous = targetWindow.__TAURI_INTERNALS__.invoke;
    targetWindow.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (Object.prototype.hasOwnProperty.call(handlers, command)) {
            return handlers[command](args, options, previous, targetWindow);
        }
        return previous(command, args, options);
    };
    return () => {
        targetWindow.__TAURI_INTERNALS__.invoke = previous;
    };
}
