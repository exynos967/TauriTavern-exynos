import test from 'node:test';
import assert from 'node:assert/strict';

import { installTavernHelperApi } from '../src/tauri/main/api/tavern-helper.js';
import { mergePersistentStateExtraIntoMessage } from '../src/tauri/main/api/agent-chat-message.js';

function createTavernHelperHarness(handler) {
    const invocations = [];
    const api = /** @type {any} */ ({});
    installTavernHelperApi(api, {
        safeInvoke: async (cmd, args) => {
            invocations.push({ cmd, args });
            return handler(cmd, args);
        },
    });
    return { api, invocations };
}

test('tavernHelper.generate consumes GenerationStreamReadResultDto chunks, terminates on done, and closes stream', async () => {
    const readSeqs = [];
    const { api, invocations } = createTavernHelperHarness((cmd, args) => {
        if (cmd === 'tavern_helper_handle') {
            assert.equal(args.request.action, 'generate');
            return {
                generationId: 'gen_stream_1',
                streaming: true,
                streamId: 'stream_1',
            };
        }
        if (cmd === 'read_generation_stream') {
            readSeqs.push(args.afterSeq);
            if (args.afterSeq === 0) {
                return {
                    status: 'running',
                    events: [
                        {
                            type: 'chunk',
                            seq: 1,
                            data: JSON.stringify({ choices: [{ delta: { content: 'Hel' } }] }),
                        },
                        {
                            type: 'chunk',
                            seq: 2,
                            data: 'event: content_block_delta\ndata: {"delta":{"text":"lo!"}}\n',
                        },
                    ],
                };
            }
            return {
                status: 'done',
                events: [{ type: 'done', seq: 3 }],
            };
        }
        if (cmd === 'close_generation_stream') {
            return null;
        }
        throw new Error(`unexpected command: ${cmd}`);
    });

    const receivedTokens = [];
    const emittedEvents = [];
    api.tavernHelper.subscribeEvents('*', (evt) => emittedEvents.push(evt));

    const result = await api.tavernHelper.generate(
        { characterName: 'Alice' },
        { should_stream: true },
        (chunk) => receivedTokens.push(chunk),
    );

    assert.deepEqual(result, { generationId: 'gen_stream_1', text: 'Hello!' });
    assert.deepEqual(readSeqs, [0, 2]);
    assert.deepEqual(receivedTokens, [
        { generationId: 'gen_stream_1', token: 'Hel', fullText: 'Hel' },
        { generationId: 'gen_stream_1', token: 'lo!', fullText: 'Hello!' },
    ]);
    assert.deepEqual(
        emittedEvents.map((e) => e.type),
        ['GENERATION_STARTED', 'STREAM_TOKEN_RECEIVED', 'STREAM_TOKEN_RECEIVED', 'GENERATION_ENDED'],
    );
    assert.equal(
        invocations.filter((i) => i.cmd === 'close_generation_stream' && i.args.streamId === 'stream_1').length,
        1,
    );
});

test('tavernHelper.generate fails fast on stream error event without hanging or swallowing error', async () => {
    let readCount = 0;
    const { api, invocations } = createTavernHelperHarness((cmd, args) => {
        if (cmd === 'tavern_helper_handle') {
            return { generationId: 'gen_err', streaming: true, streamId: 'stream_err' };
        }
        if (cmd === 'read_generation_stream') {
            readCount += 1;
            if (readCount > 3) {
                throw new Error('infinite poll detected');
            }
            if (args.afterSeq === 0) {
                return {
                    status: 'error',
                    events: [
                        { type: 'chunk', seq: 1, data: JSON.stringify({ choices: [{ delta: { content: 'partial' } }] }) },
                        { type: 'error', seq: 2, message: 'upstream 502 bad gateway' },
                    ],
                };
            }
            return { status: 'error', events: [] };
        }
        if (cmd === 'close_generation_stream') {
            return null;
        }
        throw new Error(`unexpected command: ${cmd}`);
    });

    const ended = [];
    api.tavernHelper.subscribeEvents('GENERATION_ENDED', (evt) => ended.push(evt.args));

    await assert.rejects(
        () => api.tavernHelper.generate({}, { should_stream: true }),
        /upstream 502 bad gateway/,
    );
    assert.equal(readCount, 1);
    assert.equal(ended.length, 1);
    assert.deepEqual(ended[0], ['partial', 'gen_err']);
    assert.equal(
        invocations.filter((i) => i.cmd === 'close_generation_stream' && i.args.streamId === 'stream_err').length,
        1,
    );
});

test('tavernHelper.generateRaw exits cleanly when stream reports cancelled status without events', async () => {
    let readCount = 0;
    const { api, invocations } = createTavernHelperHarness((cmd) => {
        if (cmd === 'tavern_helper_handle') {
            return { generationId: 'gen_cancel', streaming: true, streamId: 'stream_cancel' };
        }
        if (cmd === 'read_generation_stream') {
            readCount += 1;
            if (readCount > 3) {
                throw new Error('infinite poll detected on cancelled stream');
            }
            return { status: 'cancelled', events: [] };
        }
        if (cmd === 'close_generation_stream') {
            return null;
        }
        throw new Error(`unexpected command: ${cmd}`);
    });

    const result = await api.tavernHelper.generateRaw({}, { should_stream: true });
    assert.deepEqual(result, { generationId: 'gen_cancel', text: '' });
    assert.equal(readCount, 1);
    assert.equal(
        invocations.filter((i) => i.cmd === 'close_generation_stream' && i.args.streamId === 'stream_cancel').length,
        1,
    );
});

test('tavernHelper sends camelCase characterName and generationId matching Rust TavernHelperRequest', async () => {
    const { api, invocations } = createTavernHelperHarness((cmd, args) => {
        if (cmd === 'tavern_helper_handle' && args.request.action === 'get_char_lorebooks') {
            return { primary: 'Chronicle', additional: ['Extra'] };
        }
        if (cmd === 'tavern_helper_handle' && args.request.action === 'stop_generation_by_id') {
            return { stoppedIds: [args.request.generationId] };
        }
        throw new Error(`unexpected: ${cmd}`);
    });

    const books = await api.tavernHelper.getCharLorebooks('Alice');
    assert.deepEqual(books, { primary: 'Chronicle', additional: ['Extra'] });
    const primary = await api.tavernHelper.getCurrentCharPrimaryLorebook('Alice');
    assert.equal(primary, 'Chronicle');
    const stopped = await api.tavernHelper.stopGenerationById('gen_99');
    assert.deepEqual(stopped, { stoppedIds: ['gen_99'] });

    assert.deepEqual(invocations.map((i) => i.args.request), [
        { action: 'get_char_lorebooks', characterName: 'Alice' },
        { action: 'get_char_lorebooks', characterName: 'Alice' },
        { action: 'stop_generation_by_id', generationId: 'gen_99' },
    ]);
});

test('mergePersistentStateExtraIntoMessage writes stateId and swipe-synced messageVars onto committed message', () => {
    const chat = [{
        mes: 'Victory!',
        swipe_id: 1,
        swipes: ['Old', 'Victory!'],
        swipe_info: [
            { extra: { tauritavern: { stateId: 'state-swipe-0', messageVars: { mood: 'calm' } } } },
            { extra: {} },
        ],
        extra: {
            tauritavern: {
                agent: { runId: 'run-42' },
            },
        },
    }];

    mergePersistentStateExtraIntoMessage(
        chat,
        0,
        {
            runId: 'run-42',
            baseStateId: 'state-0',
            changeCount: 0,
            messageVars: { mood: 'alert', turnTag: 'boss' },
        },
        'state-ejs-1',
    );

    assert.equal(chat[0].extra.tauritavern.stateId, 'state-ejs-1');
    assert.deepEqual(chat[0].extra.tauritavern.messageVars, { mood: 'alert', turnTag: 'boss' });
    assert.equal(chat[0].swipe_info[1].extra.tauritavern.stateId, 'state-ejs-1');
    assert.deepEqual(chat[0].swipe_info[1].extra.tauritavern.messageVars, { mood: 'alert', turnTag: 'boss' });
    // Swipe 0 stays completely isolated.
    assert.equal(chat[0].swipe_info[0].extra.tauritavern.stateId, 'state-swipe-0');
    assert.deepEqual(chat[0].swipe_info[0].extra.tauritavern.messageVars, { mood: 'calm' });
});
