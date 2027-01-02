import assert from 'node:assert/strict';
import test from 'node:test';

import { consumeGenerationStream, serveGenerationStream } from '../src/tauri/main/services/ai/generation-stream.js';

function installBrowserShims() {
    globalThis.window ??= {};
    globalThis.document ??= {};
    Object.defineProperty(globalThis.document, 'visibilityState', {
        configurable: true,
        value: 'visible',
    });
    globalThis.document.hasFocus = () => true;
    globalThis.localStorage ??= {
        getItem: () => null,
        setItem: () => {},
        removeItem: () => {},
    };
}

test('generation stream retries one failed cursor read', async () => {
    const cursors = [];
    const status = await consumeGenerationStream({
        streamId: 'stream-1',
        isClosed: () => false,
        onEvent: () => {},
        safeInvoke: async (_command, { afterSeq }) => {
            cursors.push(afterSeq);
            if (cursors.length === 1) {
                throw new Error('temporary invoke failure');
            }
            return { events: [], status: 'done' };
        },
    });

    assert.equal(status, 'done');
    assert.deepEqual(cursors, [0, 0]);

    let failedReads = 0;
    await assert.rejects(
        consumeGenerationStream({
            streamId: 'stream-2',
            isClosed: () => false,
            onEvent: () => {},
            safeInvoke: async () => {
                failedReads += 1;
                throw new Error('persistent invoke failure');
            },
        }),
        /persistent invoke failure/,
    );
    assert.equal(failedReads, 2);
});

test('generation stream advances afterSeq and closes the Rust session via ai-generation-ipc', async () => {
    installBrowserShims();
    const { createAiGenerationIpc } = await import('../src/scripts/tauri/ipc/ai-generation-ipc.js');
    const calls = [];
    let closeSession;
    const closed = new Promise((resolve) => {
        closeSession = resolve;
    });

    const client = createAiGenerationIpc({
        safeInvoke: async (command, args) => {
            calls.push({ command, args });
            if (command === 'start_chat_completion_stream') {
                assert.equal('onEvent' in args, false);
                return null;
            }
            if (command === 'read_generation_stream') {
                if (args.afterSeq === 0) {
                    return {
                        events: [{ type: 'chunk', seq: 1, data: '{"choices":[]}' }],
                        status: 'running',
                    };
                }
                assert.equal(args.afterSeq, 1);
                return {
                    events: [{ type: 'done', seq: 2 }],
                    status: 'done',
                };
            }
            if (command === 'close_generation_stream') {
                closeSession();
                return null;
            }
            throw new Error(`Unexpected invoke: ${command}`);
        },
    });

    const response = await client.generateChatCompletion({ stream: true, type: 'quiet' });

    assert.equal(response.status, 200);
    assert.equal(await response.text(), 'data: {"choices":[]}\n\ndata: [DONE]\n\n');
    await closed;

    const streamCalls = calls.filter(({ command }) => command.includes('_stream'));
    assert.deepEqual(streamCalls.map(({ command }) => command), [
        'start_chat_completion_stream',
        'read_generation_stream',
        'read_generation_stream',
        'close_generation_stream',
    ]);
    assert.equal(streamCalls[0].args.streamId, streamCalls[3].args.streamId);
});

test('mid-stream errors emit a final error frame without [DONE], preserve partial chunks, and close the Rust session', async () => {
    installBrowserShims();
    const { createAiGenerationIpc } = await import('../src/scripts/tauri/ipc/ai-generation-ipc.js');
    let closedStreamId = null;

    const client = createAiGenerationIpc({
        safeInvoke: async (command, args) => {
            if (command === 'start_chat_completion_stream') {
                return null;
            }
            if (command === 'read_generation_stream') {
                if (args.afterSeq === 0) {
                    return {
                        events: [{ type: 'chunk', seq: 1, data: '{"choices":[{"delta":{"content":"first"}}]}' }],
                        status: 'running',
                    };
                }
                return {
                    events: [{ type: 'error', seq: 2, message: 'upstream dropped connection' }],
                    status: 'error',
                };
            }
            if (command === 'close_generation_stream') {
                closedStreamId = args.streamId;
                return null;
            }
            throw new Error(`Unexpected invoke: ${command}`);
        },
    });

    const response = await client.generateChatCompletion({ stream: true, type: 'quiet' });
    assert.equal(response.status, 200);
    assert.equal(
        await response.text(),
        'data: {"choices":[{"delta":{"content":"first"}}]}\n\ndata: {"error":{"message":"upstream dropped connection"}}\n\n',
    );
    assert.equal(typeof closedStreamId, 'string');
});

test('cancelling the response closes the Rust session while a frame is pending', async () => {
    const commands = [];
    const chunkReported = Promise.withResolvers();
    let finished = 0;
    const response = await serveGenerationStream({
        start: async () => {},
        safeInvoke: async (command) => {
            commands.push(command);
            if (command === 'read_generation_stream') {
                return commands.length === 1
                    ? { events: [{ type: 'chunk', seq: 1, data: '{"choices":[]}' }], status: 'running' }
                    : new Promise(() => {});
            }
        },
        lifecycle: {
            reportStreamChunk: () => chunkReported.resolve(),
            finish: () => { finished += 1; },
        },
    });

    await chunkReported.promise;
    await response.body.cancel();

    assert.equal(commands.at(-1), 'close_generation_stream');
    assert.equal(finished, 1);
});
