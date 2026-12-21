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

test('P1-R3-08: setSettingsRevisionSyncHandler syncs settingsRevisionTransition across worldbook rebind, global variables, generate, triggerSlash, and applyOutputSideEffects', async () => {
    const synced = [];
    const { api } = createTavernHelperHarness((cmd, args) => {
        if (cmd === 'tavern_helper_handle') {
            switch (args.request.action) {
                case 'rebind_global_worldbooks':
                    if (args.request.names[0] === 'LegacyBook') return ['LegacyBook'];
                    return {
                        names: args.request.names,
                        settingsRevisionTransition: { fromRevision: 1, toRevision: 2 },
                    };
                case 'replace_variables':
                    return {
                        scope: 'global',
                        scopeKey: 'global',
                        revision: 5,
                        variables: { theme: 'dark' },
                        settingsRevisionTransition: { fromRevision: 2, toRevision: 3 },
                    };
                case 'delete_variable':
                    return {
                        scope: 'global',
                        scopeKey: 'global',
                        revision: 6,
                        variables: {},
                        deleteOccurred: true,
                        settingsRevisionTransition: { fromRevision: 3, toRevision: 4 },
                    };
                case 'generate':
                    return {
                        generationId: 'gen_rev_1',
                        streaming: false,
                        text: 'done',
                        committedScopes: [{ scope: 'global', scopeKey: 'global', revision: 7, variables: { rank: 'S' } }],
                        settingsRevisionTransition: { fromRevision: 4, toRevision: 5 },
                    };
                case 'trigger_slash':
                    return {
                        pipe: 'ok',
                        echoes: [],
                        mutatedChat: false,
                        mutatedVariables: true,
                        mutatedWorldInfo: false,
                        triggerRequested: false,
                        committedScopes: [{ scope: 'global', scopeKey: 'global', revision: 8, variables: { rank: 'SS' } }],
                        settingsRevisionTransition: { fromRevision: 5, toRevision: 6 },
                    };
            }
        }
        if (cmd === 'prompt_template_handle' && args.request.action === 'apply_output_side_effects') {
            return {
                applied: true,
                committedScopes: [{ scope: 'global', scopeKey: 'global', revision: 9, variables: { rank: 'SSS' } }],
                settingsRevisionTransition: { fromRevision: 6, toRevision: 7 },
            };
        }
        throw new Error(`unexpected command: ${cmd}`);
    });

    api.tavernHelper.setSettingsRevisionSyncHandler((transition, nextGlobals) => {
        synced.push({ transition, nextGlobals });
    });

    // New DTO shape returns names array and syncs transition with null globals
    assert.deepEqual(await api.tavernHelper.rebindGlobalWorldbooks(['LoreA', 'LoreB']), ['LoreA', 'LoreB']);
    // Legacy string[] shape remains supported without calling handler
    assert.deepEqual(await api.tavernHelper.rebindGlobalWorldbooks(['LegacyBook']), ['LegacyBook']);
    await api.tavernHelper.replaceVariables({}, { theme: 'dark' }, { scope: 'global' });
    await api.tavernHelper.deleteVariable({}, 'theme', { scope: 'global' });
    await api.tavernHelper.generate({}, {});
    await api.tavernHelper.triggerSlash({}, '/setglobalvar key=rank SS');
    await api.promptTemplate.applyOutputSideEffects({ stableChatId: 'c1', messageIndex: 0, swipeId: 0, content: 'ok' });

    assert.deepEqual(synced, [
        { transition: { fromRevision: 1, toRevision: 2 }, nextGlobals: null },
        { transition: { fromRevision: 2, toRevision: 3 }, nextGlobals: { theme: 'dark' } },
        { transition: { fromRevision: 3, toRevision: 4 }, nextGlobals: {} },
        { transition: { fromRevision: 4, toRevision: 5 }, nextGlobals: { rank: 'S' } },
        { transition: { fromRevision: 5, toRevision: 6 }, nextGlobals: { rank: 'SS' } },
        { transition: { fromRevision: 6, toRevision: 7 }, nextGlobals: { rank: 'SSS' } },
    ]);
});

test('P1-R3-11: generate & triggerSlash broadcast authoritative committedScopes and never fabricate local revision or bogus chat:<key>', async () => {
    let nextSlashResponse;
    const { api } = createTavernHelperHarness((cmd, args) => {
        if (cmd === 'tavern_helper_handle' && args.request.action === 'generate') {
            return {
                generationId: 'gen_scopes',
                streaming: false,
                text: 'hello',
                committedScopes: [
                    { scope: 'chat', scopeKey: 'chat:c-1:floor:2:0', revision: 11, variables: { hp: 80 } },
                    { scope: 'global', scopeKey: 'global', revision: 4, variables: { world: 'Edo' } },
                ],
            };
        }
        if (cmd === 'tavern_helper_handle' && args.request.action === 'trigger_slash') {
            return nextSlashResponse;
        }
        if (cmd === 'tavern_helper_handle' && args.request.action === 'replace_variables') {
            return { scope: 'chat', scopeKey: 'chat:c-1', variables: { noRev: true } };
        }
        throw new Error(`unexpected command: ${cmd}`);
    });

    const mirrorEvents = [];
    api.tavernHelper.onMirrorSync((p) => mirrorEvents.push(p));

    // 1. generate broadcasts every committedScopes entry via onMirrorSync
    await api.tavernHelper.generate({ stableChatId: 'c-1' }, {});
    assert.deepEqual(mirrorEvents, [
        { scopeKey: 'chat:c-1:floor:2:0', scope: 'chat', revision: 11, variables: { hp: 80 } },
        { scopeKey: 'global', scope: 'global', revision: 4, variables: { world: 'Edo' } },
    ]);

    // 2. triggerSlash broadcasts authoritative committedScopes (including historical floor scopeKey & Rust revision)
    mirrorEvents.length = 0;
    nextSlashResponse = {
        pipe: 'ok',
        echoes: [],
        mutatedChat: false,
        mutatedVariables: true,
        mutatedWorldInfo: false,
        triggerRequested: false,
        committedScopes: [
            { scope: 'chat', scopeKey: 'chat:c-1:floor:0:0', revision: 9, variables: { floor0: true } },
        ],
    };
    await api.tavernHelper.triggerSlash({ stableChatId: 'c-1', messageId: 0 }, '/setvar key=floor0 true');
    assert.deepEqual(mirrorEvents, [
        { scopeKey: 'chat:c-1:floor:0:0', scope: 'chat', revision: 9, variables: { floor0: true } },
    ]);

    // 3. triggerSlash with empty/absent committedScopes MUST NOT fabricate a bogus local revision or live chat:<key>
    mirrorEvents.length = 0;
    nextSlashResponse = {
        pipe: 'ok',
        echoes: [],
        mutatedChat: false,
        mutatedVariables: false,
        mutatedWorldInfo: false,
        triggerRequested: false,
        chatVariables: { legacyOnly: 1 },
        globalVariables: { gLegacy: 1 },
        committedScopes: [],
    };
    await api.tavernHelper.triggerSlash({ stableChatId: 'c-1' }, '/echo hi');
    assert.equal(mirrorEvents.length, 0, 'triggerSlash without committedScopes must never fabricate mirrorSync events');

    // 4. Variable mutation without Rust revision MUST NOT fabricate fake local JS revision counter
    mirrorEvents.length = 0;
    await api.tavernHelper.replaceVariables({ stableChatId: 'c-1' }, { noRev: true }, { scope: 'chat' });
    assert.equal(mirrorEvents.length, 1);
    assert.equal('revision' in mirrorEvents[0], false, 'must never fabricate fake local JS revision counter');
});

test('P1-R4-08: triggerSlash replays chained settingsRevisionTransitions [A->B, B->C] in order', async () => {
    let trackedHash = 'hash-A';
    const transitionLog = [];
    const { api } = createTavernHelperHarness((cmd, args) => {
        if (cmd === 'tavern_helper_handle' && args.request.action === 'trigger_slash') {
            return {
                pipe: 'done',
                echoes: [],
                mutatedChat: false,
                mutatedVariables: true,
                mutatedWorldInfo: false,
                triggerRequested: false,
                committedScopes: [{ scope: 'global', scopeKey: 'global', revision: 12, variables: { step: 'C' } }],
                settingsRevisionTransition: {
                    previous: { hash_algorithm: 'sha256', settings_hash: 'hash-B' },
                    current: { hash_algorithm: 'sha256', settings_hash: 'hash-C' },
                },
                settingsRevisionTransitions: [
                    {
                        previous: { hash_algorithm: 'sha256', settings_hash: 'hash-A' },
                        current: { hash_algorithm: 'sha256', settings_hash: 'hash-B' },
                    },
                    {
                        previous: { hash_algorithm: 'sha256', settings_hash: 'hash-B' },
                        current: { hash_algorithm: 'sha256', settings_hash: 'hash-C' },
                    },
                ],
            };
        }
        throw new Error(`unexpected command: ${cmd}`);
    });

    api.tavernHelper.setSettingsRevisionSyncHandler((transition, reconciledGlobals) => {
        transitionLog.push({ transition, reconciledGlobals });
        assert.equal(transition.previous.settings_hash, trackedHash, 'transition previous hash must chain strictly from current tracked revision');
        trackedHash = transition.current.settings_hash;
    });

    await api.tavernHelper.triggerSlash({ stableChatId: 'c1' }, '/setglobalvar key=a 1 | /setglobalvar key=b 2');
    assert.equal(trackedHash, 'hash-C', 'chained settingsRevisionTransitions [A->B, B->C] must converge tracked revision from A to C');
    assert.equal(transitionLog.length, 2);
    assert.equal(transitionLog[0].reconciledGlobals, null);
    assert.deepEqual(transitionLog[1].reconciledGlobals, { step: 'C' });
});

test('P1-R4-04: variable IPC normalizes mixed snake_case/camelCase options to canonical camelCase-only DTOs', async () => {
    const { api, invocations } = createTavernHelperHarness((cmd, args) => {
        if (cmd === 'tavern_helper_handle') {
            return { scope: args.request.option?.scope ?? 'chat', scopeKey: 'script:["character","Hero","S1"]', revision: 1, variables: {} };
        }
        throw new Error(`unexpected command: ${cmd}`);
    });

    const mixedOpt = {
        type: 'script',
        script_scope_kind: 'character',
        scriptScopeKind: 'character',
        script_owner_id: 'Hero',
        scriptOwnerId: 'Hero',
        script_id: 'S1',
        scriptId: 'S1',
        expected_revision: 4,
    };
    await api.tavernHelper.getVariables({}, mixedOpt);
    await api.tavernHelper.replaceVariables({}, { x: 1 }, mixedOpt);
    await api.tavernHelper.insertOrAssignVariables({}, { x: 2 }, mixedOpt);
    await api.tavernHelper.insertVariables({}, { x: 3 }, mixedOpt);
    await api.tavernHelper.deleteVariable({}, 'x', mixedOpt);

    const varReqs = invocations.map((i) => i.args.request.option);
    assert.equal(varReqs.length, 5);
    for (const opt of varReqs) {
        assert.deepEqual(opt, {
            scope: 'script',
            scriptScopeKind: 'character',
            scriptOwnerId: 'Hero',
            scriptId: 'S1',
            expectedRevision: 4,
        });
    }
});

test('P1-R5-03: replaceScopeScripts and replaceScriptTrees forward preserveForeignDataExceptScriptId cleanly to replace_scope_scripts IPC', async () => {
    const { api, invocations } = createTavernHelperHarness((cmd, args) => {
        if (cmd === 'tavern_helper_handle' && args.request.action === 'replace_scope_scripts') {
            return args.request.scripts;
        }
        throw new Error(`unexpected command: ${cmd}`);
    });
    const trees = [{ id: 'script-b', scopeKind: 'character', ownerId: 'Alice', name: 'B', data: { ok: 1 } }];

    await api.tavernHelper.replaceScopeScripts('character', 'Alice', trees, { preserveForeignDataExceptScriptId: 'script-b' });
    await api.tavernHelper.replaceScriptTrees({ scope: 'character', ownerId: 'Alice', scripts: trees, preserveForeignDataExceptScriptId: 'script-b' });
    await api.tavernHelper.replaceScriptTrees({ scope: 'character', ownerId: 'Alice' }, trees, { preserveForeignDataExceptScriptId: '' });
    await api.tavernHelper.replaceScopeScripts('character', 'Alice', trees);

    assert.deepEqual(invocations.map((i) => i.args.request), [
        { action: 'replace_scope_scripts', scope: 'character', ownerId: 'Alice', scripts: trees, preserveForeignDataExceptScriptId: 'script-b' },
        { action: 'replace_scope_scripts', scope: 'character', ownerId: 'Alice', scripts: trees, preserveForeignDataExceptScriptId: 'script-b' },
        { action: 'replace_scope_scripts', scope: 'character', ownerId: 'Alice', scripts: trees, preserveForeignDataExceptScriptId: '' },
        { action: 'replace_scope_scripts', scope: 'character', ownerId: 'Alice', scripts: trees },
    ]);
});
