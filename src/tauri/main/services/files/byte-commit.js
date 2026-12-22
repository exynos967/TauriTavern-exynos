// @ts-check
import { encodeIpcByteBody } from './ipc-byte-body.js';
import { BYTE_HEADERS } from '../../kernel/byte-protocol.js';

/**
 * @typedef {'chat' | 'settings' | 'world_info' | 'extension_store'} ChunkedCommitDomain
 * @typedef {(command: any, args?: any, options?: any) => Promise<any>} ChunkedCommitInvokeFn
 */

/**
 * Own a bounded byte commit from begin through finish/abort.
 * Callers capture their immutable snapshot before entering this asynchronous boundary.
 *
 * @param {{
 *   begin: () => Promise<{ sessionId?: unknown; maxFrameBytes?: unknown } | null | undefined>;
 *   frames: (maxFrameBytes: number) => Iterable<Uint8Array> | AsyncIterable<Uint8Array>;
 *   append: (body: Uint8Array | { data: string }, options: { headers: Record<string, string> }) => Promise<unknown>;
 *   finish: (sessionId: string, expectedSize: number) => Promise<any>;
 *   abort: (sessionId: string) => Promise<unknown>;
 * }} params
 * @returns {Promise<any>}
 */
export async function commitBytes({ begin, frames, append, finish, abort }) {
    const session = await begin();
    const sessionId = String(session?.sessionId || '').trim();
    if (!sessionId) throw new Error('Host did not return a commit session id');

    let offset = 0;
    try {
        const maxFrameBytes = Number(session?.maxFrameBytes);
        if (!Number.isSafeInteger(maxFrameBytes) || maxFrameBytes < 4) {
            throw new Error('Host returned an invalid commit frame limit');
        }
        for await (const frame of frames(maxFrameBytes)) {
            const { body, headers: encodingHeaders } = encodeIpcByteBody(frame);
            const headers = { ...encodingHeaders, [BYTE_HEADERS.sessionId]: sessionId, [BYTE_HEADERS.offset]: String(offset) };
            const accepted = Number(await append(body, { headers }));
            if (accepted !== offset + frame.byteLength) {
                throw new Error(`Host commit returned unexpected offset ${accepted}`);
            }
            offset = accepted;
        }
    } catch (error) {
        try {
            await abort(sessionId);
        } catch (abortError) {
            throw new AggregateError([error, abortError], error instanceof Error ? error.message : undefined);
        }
        throw error;
    }

    // Finish consumes the host session on success and failure alike.
    return await finish(sessionId, offset);
}

/**
 * Own a bounded chunked commit on the unified 4-command `chunked_commit` wire protocol
 * (`begin_chunked_commit`, `append_chunked_commit_chunk`, `finish_chunked_commit`, `abort_chunked_commit`).
 *
 * @param {{
 *   invoke: ChunkedCommitInvokeFn;
 *   domain: ChunkedCommitDomain;
 *   beginPayload?: Record<string, unknown>;
 *   frames: (maxFrameBytes: number) => Iterable<Uint8Array> | AsyncIterable<Uint8Array>;
 *   finishPayload?: Record<string, unknown>;
 * }} params
 * @returns {Promise<any>}
 */
export function commitChunkedDomain({
    invoke,
    domain,
    beginPayload = {},
    frames,
    finishPayload = {},
}) {
    return commitBytes({
        begin: () => invoke('begin_chunked_commit', { request: { domain, ...beginPayload } }),
        frames,
        append: (body, options) => invoke('append_chunked_commit_chunk', body, {
            ...options,
            headers: {
                ...(options?.headers ?? {}),
                [BYTE_HEADERS.commitDomain]: domain,
            },
        }),
        finish: (sessionId, expectedSize) => invoke('finish_chunked_commit', {
            request: { domain, sessionId, expectedSize, ...finishPayload },
        }),
        abort: sessionId => invoke('abort_chunked_commit', {
            request: { domain, sessionId },
        }),
    });
}
