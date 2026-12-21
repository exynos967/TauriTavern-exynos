import test from 'node:test';
import assert from 'node:assert/strict';

import { buildScopeContext, validateMirrorIdentityAndEpoch } from '../src/tauri/main/services/tavern-helper/protocol.js';
import {
    isRawSnapshotDtoPayload,
    isRealChatSwitch,
    mergeSameRevPendingScopeMirror,
    pruneLatestMirrorForSameChatSwitch,
    refreshScopedRuntimeWithSnapshot,
    stampMirrorEpoch,
    syncScopedRuntimeWithSnapshot,
} from '../src/tauri/main/services/tavern-helper/mirror-validation.js';
import { buildScopedRuntimeContextAndFallback } from '../src/tauri/main/services/tavern-helper/scoped-script-utils.js';
import { mountTavernHelperSandbox } from '../src/tauri/main/services/tavern-helper/sandbox-host-controller.js';
import {
    makeScriptKey,
    projectSnapshotToMirror,
} from '../src/tauri/main/services/tavern-helper/scoped-script-runtime.js';
import {
    makeScript,
    withLiveScopedRuntimeHarness,
    withMockDomHost,
} from './helpers/tavern-helper-vm-harness.mjs';

test('R9-01 (P1-R8-01): same-chat switch when getContextSnapshot fails/returns null MUST NOT reset chat (formal bootstrap path & runtime)', async () => {
    // Live end-to-end verification via formal syncScopedRuntimeWithSnapshot helper
    let snapMode = 'ok-B-P';
    const store = {
        'global:': [makeScript({ id: 'g-r901', scopeKind: 'global', ownerId: '', contentSha256: 'sha-g901', approvedSha256: 'sha-g901' })],
        'preset:P': [makeScript({ id: 'p-r901', scopeKind: 'preset', ownerId: 'P', contentSha256: 'sha-p901', approvedSha256: 'sha-p901' })],
        'preset:Q': [makeScript({ id: 'q-r901', scopeKind: 'preset', ownerId: 'Q', contentSha256: 'sha-q901', approvedSha256: 'sha-q901' })],
    };
    const snapshotBridge = {
        async getContextSnapshot() {
            if (snapMode === 'ok-B-P') {
                return {
                    revision: 3,
                    chatId: 'B',
                    presetName: 'P',
                    characterStorageId: 'Alice',
                    chat: [{ mes: 'msg0' }, { mes: 'msg1' }],
                    lastMessageId: 1,
                    latestSwipeId: 2,
                    variables: { gold: 42 },
                    presetVariables: { style: 'P' },
                };
            }
            if (snapMode === 'throw') throw new Error('transient snapshot IPC failure');
            return null;
        },
    };

    await withLiveScopedRuntimeHarness(store, async ({ runtime, bridge, mountedVms, sentByScript, flush }) => {
        const kGlobal = makeScriptKey('global', '', 'g-r901');
        const kPresetQ = makeScriptKey('preset', 'Q', 'q-r901');

        // Initial hydration on Chat B + Preset P via formal bootstrap helper
        const ctxBP = { stableChatId: 'B', characterId: 'Alice', presetName: 'P', contextEpoch: 1 };
        const fbBP = { contextEpoch: 1, chatId: 'B', characterStorageId: 'Alice', presetName: 'P' };
        await syncScopedRuntimeWithSnapshot({ bridge, runtime, ctx: ctxBP, fallback: fbBP, epoch: 1 });
        await flush();

        const globalSb = mountedVms.get(kGlobal).sandbox;
        assert.equal(globalSb.getLastMessageId(), 1);
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { gold: 42 });
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'preset' })), { style: 'P' });

        // Same-chat switch Preset P -> Q on Chat B when getContextSnapshot THROWS!
        snapMode = 'throw';
        const sentBeforeThrow = sentByScript.get(kGlobal).length;
        const ctxBQ = { stableChatId: 'B', characterId: 'Alice', presetName: 'Q', contextEpoch: 2 };
        const fbBQ = { contextEpoch: 2, chatId: 'B', characterStorageId: 'Alice', presetName: 'Q' };
        await syncScopedRuntimeWithSnapshot({ bridge, runtime, ctx: ctxBQ, fallback: fbBQ, epoch: 2 });
        await flush();

        const msgsAfterThrow = sentByScript.get(kGlobal).slice(sentBeforeThrow);
        assert.equal(msgsAfterThrow.some((m) => m.reset === true), false, 'failed snapshot on same-chat switch must NEVER send reset:true');
        assert.equal(globalSb.getLastMessageId(), 1, 'Chat B lastMessageId must stay 1');
        assert.equal(globalSb.SillyTavern.getContext().chat.length, 2, 'Chat B messages must stay intact');
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { gold: 42 }, 'Chat B variables must NOT be wiped');
        assert.deepEqual(structuredClone(globalSb.getAllVariables().preset), {}, 'old Preset P vars must be cleared');

        // Newly mounted Preset Q script also receives preserved Chat B state without Preset P leak
        const qSb = mountedVms.get(kPresetQ).sandbox;
        assert.equal(qSb.getLastMessageId(), 1);
        assert.deepEqual(structuredClone(qSb.getVariables({ type: 'chat' })), { gold: 42 });
        assert.deepEqual(structuredClone(qSb.getAllVariables().preset), {});

        // Same-chat switch when getContextSnapshot returns null also preserves Chat B
        snapMode = 'null';
        await syncScopedRuntimeWithSnapshot({ bridge, runtime, ctx: { ...ctxBQ, contextEpoch: 3 }, fallback: { ...fbBQ, contextEpoch: 3 }, epoch: 3 });
        await flush();
        assert.equal(globalSb.getLastMessageId(), 1);
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { gold: 42 });

        // Contrast: switching to a DIFFERENT chat C when getContextSnapshot returns null MUST reset Chat B!
        const ctxC = { stableChatId: 'C', characterId: 'Alice', presetName: 'Q', contextEpoch: 4 };
        const fbC = { contextEpoch: 4, chatId: 'C', characterStorageId: 'Alice', presetName: 'Q' };
        await syncScopedRuntimeWithSnapshot({ bridge, runtime, ctx: ctxC, fallback: fbC, epoch: 4 });
        await flush();
        assert.equal(globalSb.getLastMessageId(), -1, 'real chat switch with null snapshot must still reset old chat');
        assert.equal(globalSb.SillyTavern.getContext().chat.length, 0);
        assert.deepEqual(structuredClone(globalSb.getAllVariables().chat), {});
    }, snapshotBridge);
});

test('R9-03 (P1-R8-01): newly mounted character script after same-chat character switch receives preserved chat messages/variables WITHOUT inheriting old character variables', async () => {
    const store = {
        'global:': [makeScript({ id: 'g-r903', scopeKind: 'global', ownerId: '', contentSha256: 'sha-g903', approvedSha256: 'sha-g903' })],
        'character:Alice': [makeScript({ id: 'c-alice-r903', scopeKind: 'character', ownerId: 'Alice', contentSha256: 'sha-a903', approvedSha256: 'sha-a903' })],
        'character:Bob': [makeScript({ id: 'c-bob-r903', scopeKind: 'character', ownerId: 'Bob', contentSha256: 'sha-b903', approvedSha256: 'sha-b903' })],
    };

    await withLiveScopedRuntimeHarness(store, async ({ runtime, mountedVms, disposedScripts, flush }) => {
        const kAlice = makeScriptKey('character', 'Alice', 'c-alice-r903');
        const kBob = makeScriptKey('character', 'Bob', 'c-bob-r903');

        // 1. Hydrate Group Chat B with speaker Alice
        await runtime.syncContext(
            { stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' }, characterId: 'Alice', characterName: 'Alice' },
            {
                revision: 4,
                contextEpoch: 1,
                chatKey: 'B',
                characterId: 'Alice',
                characterStorageId: 'Alice',
                name2: 'Alice',
                chat: [{ mes: 'turn-0' }, { mes: 'turn-1' }],
                chatMetadata: { topic: 'tavern-night' },
                lastMessageId: 1,
                latestSwipeId: 0,
                variables: { chat: { gold: 99, quest: 'dragon' }, character: { aliceSecret: 'sword', hp: 100 }, global: { world: 'Edo' } },
                worldbooks: { names: ['G', 'AliceBook', 'ChatBook'], globalNames: ['G'], charBooks: { primary: 'AliceBook', additional: ['SubA'] }, chatBookName: 'ChatBook' },
            },
            { epoch: 1, resetOnSwitch: true },
        );
        await flush();

        // 2. Switch speaker Alice -> Bob on SAME Group Chat B with null snapshot
        await runtime.syncContext(
            { stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' }, characterId: 'Bob', characterName: 'Bob' },
            null,
            { epoch: 2, resetOnSwitch: true },
        );
        await flush();

        assert.ok(disposedScripts.includes(kAlice), 'Alice script must be disposed');
        const bobEntry = mountedVms.get(kBob);
        assert.ok(bobEntry, 'Bob character script must mount');
        const bobSb = bobEntry.sandbox;

        // Bob MUST receive preserved chat messages, chatMetadata, lastMessageId, and chat/global variables
        assert.equal(bobSb.getLastMessageId(), 1, 'newly mounted Bob must preserve lastMessageId === 1');
        assert.deepEqual(JSON.parse(JSON.stringify(bobSb.SillyTavern.getContext().chat)), [{ mes: 'turn-0' }, { mes: 'turn-1' }], 'newly mounted Bob must preserve chat messages');
        assert.deepEqual(JSON.parse(JSON.stringify(bobSb.SillyTavern.getContext().chatMetadata)), { topic: 'tavern-night' });
        assert.deepEqual(structuredClone(bobSb.getVariables({ type: 'chat' })), { gold: 99, quest: 'dragon' }, 'newly mounted Bob must preserve chat variables');
        assert.deepEqual(structuredClone(bobSb.getVariables({ type: 'chat', message_id: 1 })), { gold: 99, quest: 'dragon' }, 'floor 1 read in newly mounted Bob must not throw OOB');
        assert.deepEqual(structuredClone(bobSb.getVariables({ type: 'global' })), { world: 'Edo' });
        assert.equal(bobSb.SillyTavern.getContext().name2, 'Bob');

        // Bob MUST NOT inherit Alice's character variables or Alice's character lorebook!
        assert.equal(bobEntry.initialMirror?.variables?.character, undefined, 'Bob initialMirror must NOT contain Alice character variables');
        assert.equal(bobEntry.initialMirror?.characterId, undefined, 'Bob initialMirror must NOT contain stale Alice characterId');
        assert.deepEqual(structuredClone(bobSb.getAllVariables().character), {}, 'Bob must NOT see Alice character variables');
        assert.equal(typeof bobSb.getVariables({ type: 'character' })?.then, 'function', 'unhydrated Bob character vars must NOT synchronously return Alice vars');
        assert.deepEqual(structuredClone(bobSb.getCharWorldbookNames('current')), { primary: null, additional: [] }, 'Bob must NOT inherit Alice char worldbooks');
    });
});

test('R9-06 (P1-R8-03): raw snapshot declared identity and epoch fields are preserved and validated BEFORE projection', async () => {
    // 1. Repro A exact payload: stale epoch:1 / contextEpoch:1 + conflicting chatKey:'A' vs chatId:'B' vs fallback contextEpoch:3 / presetName:'Q' MUST be rejected (null)
    const rejectedReproA = projectSnapshotToMirror(
        { epoch: 1, contextEpoch: 1, chatKey: 'A', chatId: 'B', presetVariables: { p: 1 } },
        { contextEpoch: 3, presetName: 'Q' },
    );
    assert.equal(rejectedReproA, null, 'conflicting raw snapshot epoch/identity vs fallback must be rejected before projection');

    // 2. Conflicting chatKey:'A' vs chatId:'B' even without epoch mismatch is rejected
    assert.equal(
        projectSnapshotToMirror({ chatKey: 'A', chatId: 'B', presetVariables: { p: 1 } }, { presetName: 'Q' }),
        null,
        'internal chatKey/chatId contradiction must be rejected before projection',
    );

    // 3. Raw snapshot without fallback preserves declared epoch and chatKey intact so downstream validator rejects it for Chat B / epoch 2
    const projectedRaw = projectSnapshotToMirror({ epoch: 1, chatKey: 'A', presetVariables: { p: 1 } });
    assert.ok(projectedRaw, 'self-consistent raw snapshot projects while preserving raw identity and epoch');
    assert.equal(projectedRaw.epoch, 1, 'raw epoch must be preserved, not dropped');
    assert.equal(projectedRaw.contextEpoch, 1, 'raw contextEpoch must reflect raw epoch');
    assert.equal(projectedRaw.chatKey, 'A', 'raw chatKey must be preserved, not dropped');
    assert.equal(
        validateMirrorIdentityAndEpoch(projectedRaw, buildScopeContext({ stableChatId: 'B', presetName: 'Q' }), 2).ok,
        false,
        'projected raw snapshot from Chat A / epoch 1 must fail validation for Chat B / epoch 2',
    );

    // 4. Conflicting raw snapshot passed through formal syncScopedRuntimeWithSnapshot & refreshScopedRuntimeWithSnapshot is rejected before reaching runtime
    const store = {
        'global:': [makeScript({ id: 'g-r906', scopeKind: 'global', ownerId: '', contentSha256: 'sha-g906', approvedSha256: 'sha-g906' })],
    };
    let snapToReturn = { revision: 2, chatKey: 'B', chatId: 'B', presetName: 'Q', variables: { safe: 1 }, presetVariables: { owner: 'Q' } };
    await withLiveScopedRuntimeHarness(store, async ({ runtime, bridge, mountedVms, flush }) => {
        const kGlobal = makeScriptKey('global', '', 'g-r906');
        const ctxBQ = { stableChatId: 'B', presetName: 'Q', contextEpoch: 3 };
        const fbBQ = { contextEpoch: 3, chatId: 'B', presetName: 'Q' };
        await syncScopedRuntimeWithSnapshot({ bridge, runtime, ctx: ctxBQ, fallback: fbBQ, epoch: 3 });
        await flush();

        const globalSb = mountedVms.get(kGlobal).sandbox;
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { safe: 1 });

        // Now backend returns poisoned raw snapshot from epoch 1 / Chat A -> refreshScopedRuntimeWithSnapshot must return false and leave Chat B intact
        snapToReturn = /** @type {any} */ ({ epoch: 1, contextEpoch: 1, chatKey: 'A', chatId: 'B', revision: 9, variables: { poisoned: 1 }, presetVariables: { p: 1 } });
        const refreshed = await refreshScopedRuntimeWithSnapshot({ bridge, runtime, ctx: ctxBQ, fallback: fbBQ, epoch: 3 });
        assert.equal(refreshed, false, 'stale/foreign raw snapshot must be rejected before projection');
        await flush();
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { safe: 1 });
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'preset' })), { owner: 'Q' });
    }, { getContextSnapshot: async () => snapToReturn });
});

test('R9-07 (P1-R8-03): syncContext rejects outer/mirror epoch conflict ({ epoch: 2 } vs mirror contextEpoch: 99) without poisoning runtime epoch', async () => {
    const store = {
        'global:': [makeScript({ id: 'g-r907', scopeKind: 'global', ownerId: '', contentSha256: 'sha-g907', approvedSha256: 'sha-g907' })],
    };

    await withLiveScopedRuntimeHarness(store, async ({ runtime, mountedVms, sentByScript, savedChats, flush }) => {
        const kGlobal = makeScriptKey('global', '', 'g-r907');

        // 1. Establish Chat B + Preset P at epoch 1
        await runtime.syncContext(
            { stableChatId: 'B', presetName: 'P' },
            { revision: 1, contextEpoch: 1, chatKey: 'B', presetName: 'P', variables: { chat: { k: 1 }, preset: { p: 'P' } } },
            { epoch: 1 },
        );
        await flush();

        // 2. Repro B exact call: outer { epoch: 2 } with conflicting mirror { chatKey: 'B', contextEpoch: 99 }
        const sentBefore = sentByScript.get(kGlobal).length;
        await runtime.syncContext(
            { stableChatId: 'B', presetName: 'Q' },
            { chatKey: 'B', contextEpoch: 99, revision: 5, variables: { chat: { poisoned: 99 } } },
            { epoch: 2 },
        );
        await flush();

        const postMirrors = sentByScript.get(kGlobal).slice(sentBefore).filter((m) => m.type === 'mirror_sync');
        assert.equal(postMirrors.some((m) => m.contextEpoch === 99 || m.mirror?.variables?.chat?.poisoned === 99), false, 'conflicting contextEpoch:99 mirror must NEVER be forwarded');

        // 3. Also test same-context syncContext with outer { epoch: 2 } vs mirror { contextEpoch: 99 }
        await runtime.syncContext(
            { stableChatId: 'B', presetName: 'Q' },
            { chatKey: 'B', contextEpoch: 99, revision: 6, variables: { chat: { poisonedAgain: 99 } } },
            { epoch: 2 },
        );
        await flush();

        // 4. Also test nextContext.contextEpoch: 99 conflicting with outer { epoch: 2 } -> completely ignored
        await runtime.syncContext(
            { stableChatId: 'C', presetName: 'R', contextEpoch: 99 },
            null,
            { epoch: 2 },
        );
        await flush();

        // 5. Runtime epoch MUST STILL be 2 (NOT poisoned to 99!): legitimate epoch-2 refreshMirror MUST return true!
        const okRefresh = runtime.refreshMirror(
            { chatKey: 'B', revision: 2, variables: { chat: { k: 2 } } },
            2,
        );
        assert.equal(okRefresh, true, 'subsequent legitimate epoch-2 refreshMirror MUST return true (runtime epoch must NOT be poisoned to 99)');
        await flush();

        const globalSb = mountedVms.get(kGlobal).sandbox;
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { k: 2 });
        const saveOk = await globalSb.SillyTavern.getContext().saveChat();
        assert.equal(saveOk, true, 'Controller & Prelude epochs must stay aligned at 2');
        assert.deepEqual(savedChats, ['B']);
    });
});

test('R10-01 (P1-R9-01): syncContext rejects stale revision without poisoning epoch or latestMirror, and syncMirror persists outer dataRevision', async () => {
    const mirror = (rev, ep) => ({
        chatKey: 'B',
        revision: rev,
        contextEpoch: ep,
        epoch: ep,
        variables: { chat: { v: rev } },
    });

    // (a1) Repro A: syncContext(ctx, mirror(5, 2), { epoch: 2 }) -> syncContext(ctx, mirror(4, 99)) rejected -> refreshMirror(mirror(6, 2), 2) succeeds
    const storeA = {
        'global:': [makeScript({ id: 'g-r1001a', scopeKind: 'global', ownerId: '', contentSha256: 'sha-g1001a', approvedSha256: 'sha-g1001a' })],
    };
    await withLiveScopedRuntimeHarness(storeA, async ({ runtime, mountedVms, flush }) => {
        const ctx = { stableChatId: 'B', characterId: 'Bob' };
        const kGlobal = makeScriptKey('global', '', 'g-r1001a');

        await runtime.syncContext(ctx, mirror(5, 2), { epoch: 2 });
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { v: 5 });

        // Stale revision 4 carrying higher epoch 99 MUST be rejected without bumping runtime epoch to 99 or overwriting latestMirror!
        await runtime.syncContext(ctx, mirror(4, 99));
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { v: 5 });

        const ok6 = runtime.refreshMirror(mirror(6, 2), 2);
        assert.equal(ok6, true, 'refreshMirror(mirror(6, 2), 2) MUST return true (epoch was NOT poisoned to 99)');
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { v: 6 });

        // (a2) Stale revision 4 at normal outer epoch 3 while mounting a new script MUST NOT boot new script with rev 4!
        storeA['global:'].push(makeScript({ id: 'g-r1001a-new', scopeKind: 'global', ownerId: '', contentSha256: 'sha-g1001a2', approvedSha256: 'sha-g1001a2' }));
        await runtime.syncContext(ctx, mirror(4, 3), { epoch: 3 });
        await flush();

        const kNew = makeScriptKey('global', '', 'g-r1001a-new');
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { v: 6 }, 'existing script must stay at rev 6');
        assert.deepEqual(structuredClone(mountedVms.get(kNew).sandbox.getVariables({ type: 'chat' })), { v: 6 }, 'newly mounted script must boot with rev 6, NOT stale rev 4');
    });

    // (b) Repro B: syncMirror({ variables: { chat: { v: 10 } } }, { dataRevision: 10 }) persists revision 10 so stale rev 6 epoch 99 fails and rev 11 epoch 2 succeeds
    const storeB = {
        'global:': [makeScript({ id: 'g-r1001b', scopeKind: 'global', ownerId: '', contentSha256: 'sha-g1001b', approvedSha256: 'sha-g1001b' })],
    };
    await withLiveScopedRuntimeHarness(storeB, async ({ runtime, mountedVms, flush }) => {
        const ctx = { stableChatId: 'B', characterId: 'Bob' };
        const kGlobal = makeScriptKey('global', '', 'g-r1001b');

        await runtime.syncContext(ctx, mirror(5, 2), { epoch: 2 });
        await flush();

        // Outer dataRevision: 10 without inner mirror.revision MUST update committedChatDataRevision & latestMirror.revision!
        runtime.syncMirror({ variables: { chat: { v: 10 } } }, { dataRevision: 10 });
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { v: 10 });

        const poisoned = runtime.refreshMirror(mirror(6, 99), 99);
        assert.equal(poisoned, false, 'stale rev 6 epoch 99 MUST be rejected after dataRevision: 10');
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { v: 10 });

        const ok11 = runtime.refreshMirror(mirror(11, 2), 2);
        assert.equal(ok11, true, 'valid rev 11 epoch 2 MUST succeed (runtime epoch NOT poisoned to 99)');
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { v: 11 });
    });
});

test('R10-05 (P1-R9-05): projectSnapshotToMirror rejects conflicting fallback identity and snake_case character_id mismatches', () => {
    // 1. Repro A: fallback from Chat A / Preset P MUST NOT backfill chat into Chat B / Preset Q when targetContext is provided
    const leaked = projectSnapshotToMirror(
        { chatKey: 'B', chatId: 'B', presetName: 'Q' },
        { chatId: 'A', presetName: 'P', chat: [{ mes: 'from A' }] },
        { stableChatId: 'B', presetName: 'Q' },
    );
    assert.equal(leaked, null, 'conflicting fallback chatId/presetName must be rejected BEFORE any backfill');

    // 2. Fallback with only conflicting chatId or only conflicting presetName is also rejected against targetContext
    assert.equal(
        projectSnapshotToMirror(
            { chatKey: 'B', chatId: 'B', presetName: 'Q' },
            { chatId: 'A', chat: [{ mes: 'from A' }] },
            { stableChatId: 'B', presetName: 'Q' },
        ),
        null,
        'fallback with foreign chatId must be rejected against targetContext',
    );
    assert.equal(
        projectSnapshotToMirror(
            { chatKey: 'B', chatId: 'B', presetName: 'Q' },
            { presetName: 'P', chat: [{ mes: 'from P' }] },
            { stableChatId: 'B', presetName: 'Q' },
        ),
        null,
        'fallback with foreign presetName must be rejected against targetContext',
    );

    // 3. Repro B: snake_case character_id: 'Alice' on raw vs characterStorageId: 'Bob' on fallback MUST be rejected (no coexistence!)
    assert.equal(
        projectSnapshotToMirror({ character_id: 'Alice' }, { characterStorageId: 'Bob' }),
        null,
        'raw character_id:Alice must conflict with fallback characterStorageId:Bob without targetContext',
    );
    assert.equal(
        projectSnapshotToMirror(
            { chatKey: 'B', character_id: 'Alice' },
            { chatId: 'B', characterStorageId: 'Bob' },
            { stableChatId: 'B' },
        ),
        null,
        'raw character_id:Alice must conflict with fallback characterStorageId:Bob even when targetContext omits character',
    );

    // 4. Legitimate bootstrap.js shape (stableChatId UUID + chatRef fileName + fallback ST chatId stem + numeric ST characterId index) still succeeds
    const valid = projectSnapshotToMirror(
        { revision: 3, chatId: 'uuid-B', character_id: 'Alice', variables: { ok: 1 } },
        { contextEpoch: 2, chatId: 'Alice - 2026', characterId: 0, characterStorageId: 'Alice', presetName: 'Q', chat: [{ mes: 'hello B' }] },
        { stableChatId: 'uuid-B', chatRef: { kind: 'character', characterId: 'Alice', fileName: 'Alice - 2026.jsonl' }, characterId: 'Alice', presetName: 'Q', contextEpoch: 2 },
    );
    assert.ok(valid, 'legitimate matching target/snapshot/fallback alias set must still project');
    assert.deepEqual(valid.chat, [{ mes: 'hello B' }]);
});

test('R10-07 (P2-R9-01): same-context syncContext with null snapshot advances epoch and newly mounted script keeps chat vars and scriptMeta hydrated', async () => {
    const store = {
        'global:': [
            makeScript({ id: 'g-r1007-old', name: 'Old Global', scopeKind: 'global', ownerId: '', contentSha256: 'sha-old', approvedSha256: 'sha-old', buttons: [{ name: 'OldBtn', visible: true }] }),
        ],
    };

    await withLiveScopedRuntimeHarness(store, async ({ runtime, mountedVms, savedChats, flush }) => {
        const ctx = { stableChatId: 'B', characterId: 'Bob', presetName: 'Q' };

        // 1. Initialize Chat B at epoch 2, rev 5 (including legacy `epoch: 2` alias!)
        await runtime.syncContext(
            ctx,
            {
                revision: 5,
                contextEpoch: 2,
                epoch: 2,
                chatKey: 'B',
                chatId: 'B',
                presetName: 'Q',
                characterId: 'Bob',
                chat: [{ mes: 'm0' }, { mes: 'm1' }],
                lastMessageId: 1,
                variables: { chat: { v: 5, quest: 'active' } },
            },
            { epoch: 2 },
        );
        await flush();

        // 2. Same-context syncContext with null snapshot (snapshot failed) advancing epoch 2 -> 3
        await runtime.syncContext(ctx, null, { epoch: 3 });
        await flush();

        // 3. Approve and mount a brand-new script at epoch 3
        store['global:'].push(
            makeScript({ id: 'g-r1007-new', name: 'New Global', scopeKind: 'global', ownerId: '', contentSha256: 'sha-new', approvedSha256: 'sha-new', buttons: [{ name: 'NewBtn', visible: true }] }),
        );
        await runtime.reconcileScope('global', '');
        await flush();

        const kNew = makeScriptKey('global', '', 'g-r1007-new');
        const newEntry = mountedVms.get(kNew);
        assert.ok(newEntry, 'new script must mount at epoch 3');
        assert.equal(newEntry.initialMirror.contextEpoch, 3, 'initialMirror.contextEpoch must be normalized to epoch 3');
        assert.equal(newEntry.initialMirror.epoch, undefined, 'stale epoch:2 alias must be stripped from initialMirror');

        const newSb = newEntry.sandbox;
        assert.deepEqual(structuredClone(newSb.getVariables({ type: 'chat' })), { v: 5, quest: 'active' }, 'newly mounted script must preserve chat variables');
        assert.equal(newSb.getLastMessageId(), 1, 'newly mounted script must preserve lastMessageId');
        assert.equal(newSb.getScriptId(), 'g-r1007-new');
        assert.equal(newSb.getScriptName(), 'New Global', 'newly mounted script must hydrate scriptMeta');
        assert.deepEqual(structuredClone(newSb.getScriptButtons()), [{ name: 'NewBtn', visible: true }]);

        const saveOk = await newSb.SillyTavern.getContext().saveChat();
        assert.equal(saveOk, true, 'newly mounted script must be aligned at epoch 3 for saveChat');
        assert.deepEqual(savedChats, ['B']);
    });
});

test('R10-08 (P2-R9-02): same-chat preset/character switch hydrates newly switched scope at same revision while rejecting stale <rev and duplicate replays', async () => {
    const store = {
        'global:': [makeScript({ id: 'g-r1008', scopeKind: 'global', ownerId: '', contentSha256: 'sha-g1008', approvedSha256: 'sha-g1008' })],
        'preset:P': [makeScript({ id: 'p-r1008', scopeKind: 'preset', ownerId: 'P', contentSha256: 'sha-p1008', approvedSha256: 'sha-p1008' })],
        'preset:Q': [makeScript({ id: 'q-r1008', scopeKind: 'preset', ownerId: 'Q', contentSha256: 'sha-q1008', approvedSha256: 'sha-q1008' })],
        'character:Alice': [makeScript({ id: 'c-alice-1008', scopeKind: 'character', ownerId: 'Alice', contentSha256: 'sha-a1008', approvedSha256: 'sha-a1008' })],
        'character:Bob': [makeScript({ id: 'c-bob-1008', scopeKind: 'character', ownerId: 'Bob', contentSha256: 'sha-b1008', approvedSha256: 'sha-b1008' })],
    };

    await withLiveScopedRuntimeHarness(store, async ({ runtime, mountedVms, flush }) => {
        const kGlobal = makeScriptKey('global', '', 'g-r1008');
        const kPresetQ = makeScriptKey('preset', 'Q', 'q-r1008');
        const kCharBob = makeScriptKey('character', 'Bob', 'c-bob-1008');

        // 1. Hydrate Chat B + Preset P + Character Alice at epoch 2, revision 5
        await runtime.syncContext(
            { stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' }, presetName: 'P', characterId: 'Alice', characterName: 'Alice' },
            {
                revision: 5,
                contextEpoch: 2,
                chatKey: 'B',
                presetName: 'P',
                characterId: 'Alice',
                chat: [{ mes: 'turn-0' }],
                lastMessageId: 0,
                variables: { chat: { v: 5 }, preset: { pVar: 1 }, character: { aVar: 1 } },
            },
            { epoch: 2 },
        );
        await flush();

        const globalSb = mountedVms.get(kGlobal).sandbox;
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { v: 5 });
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'preset' })), { pVar: 1 });

        // 2. Same-chat Preset P -> Q switch at epoch 3 (initially null snapshot -> Preset Q script mounts unhydrated for preset scope)
        await runtime.syncContext(
            { stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' }, presetName: 'Q', characterId: 'Alice', characterName: 'Alice' },
            null,
            { epoch: 3 },
        );
        await flush();

        const qSb = mountedVms.get(kPresetQ).sandbox;
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { v: 5 });
        assert.deepEqual(structuredClone(globalSb.getAllVariables().preset), {});
        assert.deepEqual(structuredClone(qSb.getVariables({ type: 'chat' })), { v: 5 });

        // 2a. Stale revision 4 (< 5) MUST still be rejected even while Preset Q is awaiting hydration!
        assert.equal(
            runtime.refreshMirror({ chatKey: 'B', presetName: 'Q', revision: 4, variables: { preset: { staleQ: 1 } } }, 3),
            false,
            'stale revision < 5 must ALWAYS be rejected',
        );
        // 2b. Same-revision 5 with epoch poisoning (99 > 3) MUST be rejected!
        assert.equal(
            runtime.refreshMirror({ chatKey: 'B', presetName: 'Q', revision: 5, contextEpoch: 99, variables: { preset: { evilQ: 1 } } }, 99),
            false,
            'same-revision 5 must NOT advance epoch to 99',
        );
        // 2c. Same-revision 5 chat-only replay WITHOUT preset data MUST be rejected!
        assert.equal(
            runtime.refreshMirror({ chatKey: 'B', presetName: 'Q', revision: 5, variables: { chat: { v: 555 } } }, 3),
            false,
            'same-revision 5 chat-only replay must be rejected',
        );

        // 2d. Valid same-revision 5 snapshot at epoch 3 carrying Preset Q variables MUST hydrate Preset Q in BOTH surviving & newly mounted scripts WITHOUT overwriting Chat B!
        assert.equal(
            runtime.refreshMirror({ chatKey: 'B', presetName: 'Q', revision: 5, variables: { chat: { v: 555 }, preset: { qVar: 42 } } }, 3),
            true,
            'same-revision 5 snapshot carrying newly switched Preset Q variables must succeed',
        );
        await flush();

        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'preset' })), { qVar: 42 }, 'surviving global script must hydrate Preset Q variables');
        assert.deepEqual(structuredClone(qSb.getVariables({ type: 'preset' })), { qVar: 42 }, 'newly mounted Preset Q script must hydrate Preset Q variables');
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { v: 5 }, 'same-revision hydration must NOT overwrite already-hydrated Chat B variables');
        assert.deepEqual(structuredClone(qSb.getVariables({ type: 'chat' })), { v: 5 });

        // 2e. Duplicate same-revision 5 replay AFTER Preset Q is hydrated MUST now be rejected!
        assert.equal(
            runtime.refreshMirror({ chatKey: 'B', presetName: 'Q', revision: 5, variables: { chat: { v: 777 }, preset: { qVar: 999 } } }, 3),
            false,
            'duplicate same-revision 5 replay after Preset Q is hydrated must be rejected',
        );
        await flush();
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'preset' })), { qVar: 42 });

        // 3. Single-step same-chat Character Alice -> Bob switch at epoch 4 with SAME revision 5 carrying Bob variables & charBooks
        await runtime.syncContext(
            { stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' }, presetName: 'Q', characterId: 'Bob', characterName: 'Bob' },
            {
                revision: 5,
                contextEpoch: 4,
                chatKey: 'B',
                presetName: 'Q',
                characterId: 'Bob',
                variables: { chat: { v: 888 }, character: { bobVar: 7 } },
                worldbooks: { charBooks: { primary: 'BobBook', additional: ['BobExtra'] } },
            },
            { epoch: 4 },
        );
        await flush();

        const bobSb = mountedVms.get(kCharBob).sandbox;
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'character' })), { bobVar: 7 });
        assert.deepEqual(structuredClone(bobSb.getVariables({ type: 'character' })), { bobVar: 7 });
        assert.deepEqual(structuredClone(globalSb.getCharWorldbookNames('current')), { primary: 'BobBook', additional: ['BobExtra'] });
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { v: 5 }, 'Chat B vars stay intact at rev 5');
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'preset' })), { qVar: 42 }, 'Preset Q vars stay intact');
    });
});

test('R11-01 (P1-R10-01): same-chat reset:true with rev 4 after rev 10 is rejected without lowering baseline, and stale syncContext never commits outer epoch 99', async () => {
    const mirror = (rev, ep, extra = {}) => ({
        chatKey: 'B',
        revision: rev,
        contextEpoch: ep,
        epoch: ep,
        variables: { chat: { v: rev } },
        ...extra,
    });

    // (a) Repro A: Chat B epoch 2 rev 10 -> same-chat syncContext & syncMirror with rev 4 & reset:true rejected; rev 6 afterwards still rejected
    const storeA = {
        'global:': [makeScript({ id: 'g-r1101a', scopeKind: 'global', ownerId: '', contentSha256: 'sha-g1101a', approvedSha256: 'sha-g1101a' })],
    };
    await withLiveScopedRuntimeHarness(storeA, async ({ runtime, mountedVms, flush }) => {
        const ctx = { stableChatId: 'B', characterId: 'Bob' };
        const kGlobal = makeScriptKey('global', '', 'g-r1101a');

        await runtime.syncContext(ctx, mirror(10, 2), { epoch: 2 });
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { v: 10 });

        // Same-chat syncContext with rev 4 & reset:true MUST be rejected and MUST NOT lower committedChatDataRevision!
        await runtime.syncContext(ctx, mirror(4, 2, { reset: true }), { epoch: 2 });
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { v: 10 });

        // Same-chat syncMirror with rev 4 & reset:true MUST also be rejected!
        runtime.syncMirror(mirror(4, 2, { reset: true }), { reset: true, contextEpoch: 2 });
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { v: 10 });

        // Subsequent rev 6 MUST still be rejected (proving baseline stayed 10, not lowered to 4!)
        assert.equal(runtime.refreshMirror(mirror(6, 2), 2), false, 'rev 6 after rejected same-chat reset rev 4 MUST still be rejected');
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { v: 10 });

        // Valid rev 11 at epoch 2 succeeds
        assert.equal(runtime.refreshMirror(mirror(11, 2), 2), true);
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { v: 11 });
    });

    // (a2) Direct Controller handle.syncMirror same-chat reset:true with rev 4 after rev 10 MUST be rejected without lowering committedChatDataRevision!
    await withMockDomHost(async ({ container, completeHandshake }) => {
        const handle = mountTavernHelperSandbox({
            container, html: '<div></div>', headless: true, bridge: null,
            context: { stableChatId: 'B', characterId: 'Bob' }, contextEpoch: 2,
            initialMirror: { revision: 10, chatKey: 'B', variables: { chat: { v: 10 } } },
        });
        const port = completeHandshake(handle.iframe);
        handle.syncMirror({ chatKey: 'B', revision: 4, reset: true, variables: { chat: { v: 4 } } }, { reset: true, contextEpoch: 2 });
        handle.syncMirror({ chatKey: 'B', revision: 6, variables: { chat: { v: 6 } } }, { contextEpoch: 2 });
        assert.equal(port.sent.filter((m) => m.type === 'mirror_sync').length, 0, 'Controller handle.syncMirror MUST reject same-chat reset rev 4 AND subsequent rev 6');
        handle.syncMirror({ chatKey: 'B', revision: 11, variables: { chat: { v: 11 } } }, { contextEpoch: 2 });
        assert.equal(port.sent.filter((m) => m.type === 'mirror_sync').length, 1, 'Controller handle.syncMirror MUST accept rev 11 > 10');
        handle.dispose();
    });

    // (b) Repro B: syncContext(ctx, mirror(10, 2), { epoch: 2 }) -> syncContext(ctx, mirror(4, 99), { epoch: 99 }) -> refreshMirror(mirror(11, 2), 2) MUST return true!
    const storeB = {
        'global:': [makeScript({ id: 'g-r1101b', scopeKind: 'global', ownerId: '', contentSha256: 'sha-g1101b', approvedSha256: 'sha-g1101b' })],
    };
    await withLiveScopedRuntimeHarness(storeB, async ({ runtime, mountedVms, savedChats, flush }) => {
        const ctx = { stableChatId: 'B', characterId: 'Bob' };
        const kGlobal = makeScriptKey('global', '', 'g-r1101b');

        await runtime.syncContext(ctx, mirror(10, 2), { epoch: 2 });
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { v: 10 });

        // Exact Repro B: outer { epoch: 99 } paired with stale candidate mirror(4, 99) MUST NOT commit epoch 99!
        await runtime.syncContext(ctx, mirror(4, 99), { epoch: 99 });
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { v: 10 });

        const ok11 = runtime.refreshMirror(mirror(11, 2), 2);
        assert.equal(ok11, true, 'refreshMirror(mirror(11, 2), 2) MUST return true (outer epoch 99 MUST NOT commit when candidate mirror fails stale check)');
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { v: 11 });
        assert.equal(await mountedVms.get(kGlobal).sandbox.SillyTavern.getContext().saveChat(), true);
        assert.deepEqual(savedChats, ['B']);
    });
});

test('R11-05 (P1-R10-05): projectSnapshotToMirror rejects conflicting snake_case chat_id and nested identity/context chatId mismatches', () => {
    // Repro A: snake_case chat_id mismatch without targetContext
    assert.equal(
        projectSnapshotToMirror({ chat_id: 'B' }, { chat_id: 'A', chat: [{ mes: 'A' }] }),
        null,
        'projectSnapshotToMirror({ chat_id: B }, { chat_id: A, ... }) MUST return null',
    );

    // Repro B: nested identity.chatId vs context.chatId mismatch without targetContext
    assert.equal(
        projectSnapshotToMirror({ identity: { chatId: 'B' } }, { context: { chatId: 'A' }, chat: [{ mes: 'A' }] }),
        null,
        'projectSnapshotToMirror({ identity: { chatId: B } }, { context: { chatId: A }, ... }) MUST return null',
    );

    // Also verify nested snapshot/mirror boxes and mixed snake/camel aliases
    assert.equal(
        projectSnapshotToMirror({ snapshot: { chat_id: 'B' } }, { mirror: { identity: { chat_id: 'A' } }, chat: [{ mes: 'A' }] }),
        null,
        'nested snapshot/mirror chat_id conflict MUST return null',
    );
    assert.equal(
        projectSnapshotToMirror({ chatRef: { kind: 'group', chatId: 'B' } }, { chat_id: 'A', chat: [{ mes: 'A' }] }),
        null,
        'chatRef group:B vs fallback chat_id:A MUST return null',
    );

    // Matching snake_case/nested identities still project cleanly
    const ok = projectSnapshotToMirror({ chat_id: 'B', revision: 2 }, { context: { chatId: 'B.jsonl' }, chat: [{ mes: 'B' }] });
    assert.ok(ok, 'matching chat_id and nested context.chatId stem must project cleanly');
    assert.deepEqual(ok.chat, [{ mes: 'B' }]);
});

test('R11-08 / R12-08: stampMirrorEpoch strips deeply nested (depth >= 5) and cyclic epochs, preserves reuse hydration, and Alice->Bob clears AliceBook with granular charVars/charBooks hydration', async () => {
    // Part 0 (R12-08): Direct stampMirrorEpoch unit verification for depth >= 5 nesting, immutability, and cycle safety
    const deep = {
        chatKey: 'B',
        epoch: 2,
        contextEpoch: 2,
        snapshot: {
            epoch: 2,
            mirror: {
                contextEpoch: 2,
                identity: {
                    epoch: 2,
                    context: {
                        contextEpoch: 2,
                        snapshot: {
                            epoch: 2,
                            contextEpoch: 2,
                            mirror: {
                                epoch: 2,
                                contextEpoch: 2,
                            },
                        },
                    },
                },
            },
        },
    };
    const stamped = /** @type {any} */ (stampMirrorEpoch(deep, 3));
    assert.ok(stamped);
    assert.equal(stamped.contextEpoch, 3);
    assert.equal(stamped.epoch, undefined);
    assert.equal(stamped.snapshot.epoch, undefined);
    assert.equal(stamped.snapshot.mirror.contextEpoch, undefined);
    assert.equal(stamped.snapshot.mirror.identity.epoch, undefined);
    assert.equal(stamped.snapshot.mirror.identity.context.contextEpoch, undefined);
    assert.equal(stamped.snapshot.mirror.identity.context.snapshot.epoch, undefined, 'depth-5 nested epoch MUST be stripped');
    assert.equal(stamped.snapshot.mirror.identity.context.snapshot.contextEpoch, undefined, 'depth-5 nested contextEpoch MUST be stripped');
    assert.equal(stamped.snapshot.mirror.identity.context.snapshot.mirror.epoch, undefined, 'depth-6 nested epoch MUST be stripped');
    assert.equal(validateMirrorIdentityAndEpoch(stamped, buildScopeContext({ stableChatId: 'B' }), 3).ok, true, 'stamped deep mirror MUST pass validation at epoch 3');
    assert.equal(deep.snapshot.mirror.identity.context.snapshot.epoch, 2, 'input object must not be mutated');

    /** @type {any} */
    const cyclic = { chatKey: 'B', epoch: 2, snapshot: { epoch: 2 } };
    cyclic.snapshot.mirror = cyclic;
    const stampedCyclic = /** @type {any} */ (stampMirrorEpoch(cyclic, 3));
    assert.ok(stampedCyclic);
    assert.equal(stampedCyclic.contextEpoch, 3);
    assert.equal(stampedCyclic.epoch, undefined);
    assert.equal(stampedCyclic.snapshot.epoch, undefined);
    assert.equal(stampedCyclic.snapshot.mirror, stampedCyclic, 'cycle reference must point to the stamped clone');
    assert.equal(validateMirrorIdentityAndEpoch(stampedCyclic, buildScopeContext({ stableChatId: 'B' }), 3).ok, true);

    // Part 1 (P2-R10-01): Initial mirror with nested snapshot.epoch:2 / mirror.epoch:2 -> same-context syncContext(ctx, null, { epoch: 3 }) -> newly mounted script hydrates cleanly!
    const store1 = {
        'global:': [
            makeScript({ id: 'g-r1108-a', name: 'G1108A', scopeKind: 'global', ownerId: '', contentSha256: 'sha-1108a', approvedSha256: 'sha-1108a', buttons: [{ name: 'BtnA', visible: true }] }),
        ],
    };
    await withLiveScopedRuntimeHarness(store1, async ({ runtime, mountedVms, savedChats, flush }) => {
        const ctx = { stableChatId: 'B', characterId: 'Bob', presetName: 'Q' };
        await runtime.syncContext(
            ctx,
            {
                revision: 5,
                contextEpoch: 2,
                epoch: 2,
                chatKey: 'B',
                chatId: 'B',
                presetName: 'Q',
                characterId: 'Bob',
                snapshot: { epoch: 2, contextEpoch: 2, identity: { epoch: 2 } },
                mirror: { epoch: 2, context: { contextEpoch: 2 } },
                chat: [{ mes: 'm0' }],
                lastMessageId: 0,
                variables: { chat: { v: 5 } },
            },
            { epoch: 2 },
        );
        await flush();

        // Advance epoch 2 -> 3 with null snapshot on same context
        await runtime.syncContext(ctx, null, { epoch: 3 });
        await flush();

        // Mount new script at epoch 3 -> nested snapshot/mirror epochs MUST be stripped so Prelude accepts initialMirror!
        store1['global:'].push(
            makeScript({ id: 'g-r1108-b', name: 'G1108B', scopeKind: 'global', ownerId: '', contentSha256: 'sha-1108b', approvedSha256: 'sha-1108b', buttons: [{ name: 'BtnB', visible: true }] }),
        );
        await runtime.reconcileScope('global', '');
        await flush();

        const kNew = makeScriptKey('global', '', 'g-r1108-b');
        const newEntry = mountedVms.get(kNew);
        assert.ok(newEntry);
        assert.equal(newEntry.initialMirror.contextEpoch, 3);
        assert.equal(newEntry.initialMirror.snapshot?.epoch, undefined, 'nested snapshot.epoch must be stripped');
        assert.equal(newEntry.initialMirror.snapshot?.contextEpoch, undefined, 'nested snapshot.contextEpoch must be stripped');
        assert.equal(newEntry.initialMirror.snapshot?.identity?.epoch, undefined, 'nested snapshot.identity.epoch must be stripped');
        assert.equal(newEntry.initialMirror.mirror?.epoch, undefined, 'nested mirror.epoch must be stripped');
        assert.equal(newEntry.initialMirror.mirror?.context?.contextEpoch, undefined, 'nested mirror.context.contextEpoch must be stripped');

        const newSb = newEntry.sandbox;
        assert.deepEqual(structuredClone(newSb.getVariables({ type: 'chat' })), { v: 5 }, 'newly mounted script must hydrate chat variables cleanly');
        assert.equal(newSb.getScriptName(), 'G1108B');
        assert.equal(await newSb.SillyTavern.getContext().saveChat(), true);
        assert.deepEqual(savedChats, ['B']);
    });

    // Part 2 (P2-R10-02): Alice has AliceBook -> same-chat Alice->Bob null snapshot immediately clears AliceBook -> same-rev Bob vars -> subsequent same-rev BobBook succeeds -> duplicates rejected!
    const store2 = {
        'global:': [makeScript({ id: 'g-r1108-char', scopeKind: 'global', ownerId: '', contentSha256: 'sha-1108c', approvedSha256: 'sha-1108c' })],
        'character:Alice': [makeScript({ id: 'c-alice-1108', scopeKind: 'character', ownerId: 'Alice', contentSha256: 'sha-a1108', approvedSha256: 'sha-a1108' })],
        'character:Bob': [makeScript({ id: 'c-bob-1108', scopeKind: 'character', ownerId: 'Bob', contentSha256: 'sha-b1108', approvedSha256: 'sha-b1108' })],
    };
    await withLiveScopedRuntimeHarness(store2, async ({ runtime, mountedVms, flush }) => {
        const kGlobal = makeScriptKey('global', '', 'g-r1108-char');
        const kBob = makeScriptKey('character', 'Bob', 'c-bob-1108');

        // 1. Hydrate Chat B + Alice with AliceBook at rev 5, epoch 2
        await runtime.syncContext(
            { stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' }, characterId: 'Alice', characterName: 'Alice' },
            {
                revision: 5,
                contextEpoch: 2,
                chatKey: 'B',
                characterId: 'Alice',
                variables: { chat: { v: 5 }, character: { a: 1 } },
                worldbooks: { names: ['AliceBook', 'BobBook'], globalNames: [], charBooks: ['AliceBook'], chatBookName: null },
            },
            { epoch: 2 },
        );
        await flush();

        const globalSb = mountedVms.get(kGlobal).sandbox;
        assert.deepEqual(structuredClone(globalSb.getCharWorldbookNames('current')), { primary: 'AliceBook', additional: [] });

        // 2. Same-chat switch Alice -> Bob with null snapshot at epoch 3: MUST immediately clear AliceBook in BOTH surviving global & newly mounted Bob scripts!
        await runtime.syncContext(
            { stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' }, characterId: 'Bob', characterName: 'Bob' },
            null,
            { epoch: 3 },
        );
        await flush();

        const bobSb = mountedVms.get(kBob).sandbox;
        assert.deepEqual(structuredClone(globalSb.getCharWorldbookNames('current')), { primary: null, additional: [] }, 'surviving script MUST immediately clear AliceBook on switch to Bob');
        assert.deepEqual(structuredClone(bobSb.getCharWorldbookNames('current')), { primary: null, additional: [] }, 'newly mounted Bob script MUST NOT see AliceBook');
        assert.deepEqual(structuredClone(globalSb.getAllVariables().character), {}, 'Alice character vars cleared');

        // 3. First same-rev 5 hydration carrying ONLY Bob character variables (NO charBooks)
        assert.equal(
            runtime.refreshMirror({ chatKey: 'B', characterId: 'Bob', revision: 5, variables: { character: { b: 1 } } }, 3),
            true,
            'same-rev 5 Bob vars-only hydration must succeed',
        );
        await flush();

        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'character' })), { b: 1 });
        assert.deepEqual(structuredClone(bobSb.getVariables({ type: 'character' })), { b: 1 });
        assert.deepEqual(structuredClone(globalSb.getCharWorldbookNames('current')), { primary: null, additional: [] }, 'Bob must still NOT see AliceBook');

        // Duplicate same-rev 5 Bob vars-only replay (still no charBooks) MUST be rejected because characterVars is already hydrated
        assert.equal(
            runtime.refreshMirror({ chatKey: 'B', characterId: 'Bob', revision: 5, variables: { character: { b: 999 } } }, 3),
            false,
            'duplicate same-rev 5 character vars replay must be rejected',
        );

        // 4. Subsequent same-rev 5 hydration carrying BobBook MUST succeed because charBooks flag stayed pending!
        assert.equal(
            runtime.refreshMirror({ chatKey: 'B', characterId: 'Bob', revision: 5, charBooks: ['BobBook'] }, 3),
            true,
            'subsequent same-rev 5 charBooks hydration must succeed while charBooks flag is pending',
        );
        await flush();

        assert.deepEqual(structuredClone(globalSb.getCharWorldbookNames('current')), { primary: 'BobBook', additional: [] }, 'surviving script must hydrate BobBook');
        assert.deepEqual(structuredClone(bobSb.getCharWorldbookNames('current')), { primary: 'BobBook', additional: [] }, 'Bob script must hydrate BobBook');
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'character' })), { b: 1 }, 'Bob character vars preserved');

        // 5. Further same-rev 5 duplicate carrying BOTH character vars & charBooks MUST now be strictly rejected!
        assert.equal(
            runtime.refreshMirror({ chatKey: 'B', characterId: 'Bob', revision: 5, variables: { character: { b: 777 } }, charBooks: ['EvilBook'] }, 3),
            false,
            'duplicate same-rev 5 replay after BOTH characterVars and charBooks are hydrated MUST be rejected',
        );
        await flush();
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'character' })), { b: 1 });
        assert.deepEqual(structuredClone(globalSb.getCharWorldbookNames('current')), { primary: 'BobBook', additional: [] });
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { v: 5 });
    });
});

test('R12-01 (Item A): enriching compatible chatRef on same stableChatId B does NOT trigger realChatChanged or reset authority', async () => {
    // 1. Direct shared isRealChatSwitch contract verification
    assert.equal(
        isRealChatSwitch(buildScopeContext({ stableChatId: 'B' }), buildScopeContext({ stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' } })),
        false,
        'enriching compatible chatRef on same stableChatId must NOT be treated as a real chat switch',
    );
    assert.equal(
        isRealChatSwitch(
            buildScopeContext({ stableChatId: 'B', chatRef: { kind: 'character', characterId: 'Alice', fileName: 'chat-1.jsonl' } }),
            buildScopeContext({ stableChatId: 'B', chatRef: { kind: 'character', characterId: 'Alice', fileName: 'chat-2.jsonl' } }),
        ),
        true,
        'switching between two disagreeing explicit chatRefs MUST still be detected as a real chat switch',
    );

    // 2. Live end-to-end Runtime + Controller + Prelude verification of exact Item A repro
    const store = {
        'global:': [
            makeScript({ id: 'g-r1201-old', scopeKind: 'global', ownerId: '', contentSha256: 'sha-1201-old', approvedSha256: 'sha-1201-old' }),
        ],
    };
    await withLiveScopedRuntimeHarness(store, async ({ runtime, mountedVms, savedChats, flush }) => {
        const kOld = makeScriptKey('global', '', 'g-r1201-old');
        const kNew = makeScriptKey('global', '', 'g-r1201-new');

        // Start on { stableChatId: 'B' } at epoch 2, rev 10
        await runtime.syncContext(
            { stableChatId: 'B' },
            { chatKey: 'B', revision: 10, contextEpoch: 2, variables: { chat: { v: 10 } } },
            { epoch: 2 },
        );
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kOld).sandbox.getVariables({ type: 'chat' })), { v: 10 });

        // Enrich compatible chatRef: { kind: 'group', chatId: 'B' } on SAME stableChatId 'B' with epoch 3, rev 4, reset: true AND mount a new script
        store['global:'].push(
            makeScript({ id: 'g-r1201-new', scopeKind: 'global', ownerId: '', contentSha256: 'sha-1201-new', approvedSha256: 'sha-1201-new' }),
        );
        await runtime.syncContext(
            { stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' } },
            { chatKey: 'B', chatRef: { kind: 'group', chatId: 'B' }, revision: 4, reset: true, contextEpoch: 3, variables: { chat: { v: 4 } } },
            { epoch: 3, resetOnSwitch: true },
        );
        await flush();

        // BOTH old and newly mounted scripts MUST stay at rev 10 (NOT drop to rev 4!)
        assert.deepEqual(structuredClone(mountedVms.get(kOld).sandbox.getVariables({ type: 'chat' })), { v: 10 }, 'old script must stay at rev 10');
        assert.deepEqual(structuredClone(mountedVms.get(kNew).sandbox.getVariables({ type: 'chat' })), { v: 10 }, 'newly mounted script must boot at rev 10, NOT rev 4');

        // Subsequent rev 6 MUST be rejected for BOTH scripts!
        assert.equal(
            runtime.refreshMirror({ chatKey: 'B', chatRef: { kind: 'group', chatId: 'B' }, revision: 6, contextEpoch: 3, variables: { chat: { v: 6 } } }, 3),
            false,
            'rev 6 MUST be rejected (baseline stayed 10)',
        );
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kOld).sandbox.getVariables({ type: 'chat' })), { v: 10 });
        assert.deepEqual(structuredClone(mountedVms.get(kNew).sandbox.getVariables({ type: 'chat' })), { v: 10 });

        // Legitimate rev 11 at epoch 3 succeeds for BOTH scripts and saveChat stays aligned at epoch 3
        assert.equal(
            runtime.refreshMirror({ chatKey: 'B', chatRef: { kind: 'group', chatId: 'B' }, revision: 11, contextEpoch: 3, variables: { chat: { v: 11 } } }, 3),
            true,
            'rev 11 at epoch 3 must succeed',
        );
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kOld).sandbox.getVariables({ type: 'chat' })), { v: 11 });
        assert.deepEqual(structuredClone(mountedVms.get(kNew).sandbox.getVariables({ type: 'chat' })), { v: 11 });
        assert.equal(await mountedVms.get(kNew).sandbox.SillyTavern.getContext().saveChat(), true);
        assert.deepEqual(savedChats, ['B']);
    });
});

test('R12-03 (Item C): ST string numeric characterId "0" projects cleanly through bootstrap adapter while non-index "0" vs "Alice" still collides', async () => {
    // 1. Production-shape SillyTavern context where setCharacterId() stores stringified array index "0"
    const st = {
        characterId: '0',
        characters: [{ avatar: 'Alice.png', name: 'Alice' }],
        chatId: 'Alice - 2026-01-01',
        chatMetadata: { integrity: 'uuid-alice-1' },
        chat: [{ mes: 'hello Alice', swipe_id: 0, variables: [{ mood: 'happy' }] }],
        name1: 'Hero',
        name2: 'Alice',
        groupId: null,
        chatCompletionSettings: { preset_settings_openai: 'MainPreset' },
        extensionSettings: { character_allowed_regex: ['Alice.png'] },
    };
    const chatRef = /** @type {const} */ ({ kind: 'character', characterId: 'Alice', fileName: 'Alice - 2026-01-01.jsonl' });
    const built1 = buildScopedRuntimeContextAndFallback({ st, chatRef, epoch: 1 });
    assert.equal(built1.fallback.characterId, 0, 'ST string UI index "0" MUST normalize to numeric 0 on fallback');
    assert.equal(built1.fallback.characterStorageId, 'Alice', 'characterStorageId MUST remain avatar stem "Alice"');
    assert.equal(built1.ctx.characterId, 'Alice', 'ctx.characterId MUST remain storage stem "Alice"');

    // 3. End-to-end through real syncScopedRuntimeWithSnapshot & refreshScopedRuntimeWithSnapshot
    let snapRev = 1;
    const store = {
        'global:': [makeScript({ id: 'g-r1203', scopeKind: 'global', ownerId: '', contentSha256: 'sha-1203', approvedSha256: 'sha-1203' })],
        'character:Alice': [makeScript({ id: 'c-r1203', scopeKind: 'character', ownerId: 'Alice', contentSha256: 'sha-c1203', approvedSha256: 'sha-c1203' })],
    };
    await withLiveScopedRuntimeHarness(store, async ({ runtime, bridge, mountedVms, flush }) => {
        const kGlobal = makeScriptKey('global', '', 'g-r1203');
        const kAlice = makeScriptKey('character', 'Alice', 'c-r1203');

        await syncScopedRuntimeWithSnapshot({ bridge, runtime, ctx: built1.ctx, fallback: built1.fallback, epoch: 1 });
        await flush();

        const globalSb = mountedVms.get(kGlobal).sandbox;
        const aliceSb = mountedVms.get(kAlice).sandbox;
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { gold: 10 }, 'syncScopedRuntimeWithSnapshot must project cleanly with ST characterId:"0"');
        assert.deepEqual(structuredClone(aliceSb.getVariables({ type: 'character' })), { bond: 7 });
        assert.equal(globalSb.SillyTavern.getContext().characterId, 0);
        assert.equal(globalSb.SillyTavern.getContext().chat.length, 1);

        // Message append refresh through refreshScopedRuntimeWithSnapshot with stringified ST characterId: "0"
        snapRev = 2;
        const st2 = { ...st, chat: [...st.chat, { mes: 'second turn', swipe_id: 0 }] };
        const built2 = buildScopedRuntimeContextAndFallback({ st: st2, chatRef, epoch: 1 });
        const refreshed = await refreshScopedRuntimeWithSnapshot({ bridge, runtime, ctx: built2.ctx, fallback: built2.fallback, epoch: 1 });
        assert.equal(refreshed, true, 'refreshScopedRuntimeWithSnapshot MUST return true with ST characterId:"0"');
        await flush();
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { gold: 20 });
        assert.equal(globalSb.SillyTavern.getContext().chat.length, 2);
    }, {
        getContextSnapshot: async () => ({
            revision: snapRev,
            chatId: 'uuid-alice-1',
            presetName: 'MainPreset',
            characterStorageId: 'Alice',
            variables: { gold: snapRev * 10 },
            presetVariables: { style: 'epic' },
            characterVariables: { bond: 7 },
        }),
    });

    // 4. Legitimate character card literally named "0.png" at index "0" also projects cleanly via adapter
    const builtZero = buildScopedRuntimeContextAndFallback({
        st: { ...st, characterId: '0', characters: [{ avatar: '0.png', name: 'Zero' }], chatId: 'Zero - 2026', name2: 'Zero' },
        chatRef: { kind: 'character', characterId: '0', fileName: 'Zero - 2026.jsonl' },
        epoch: 1,
    });
    assert.equal(builtZero.fallback.characterId, 0);
    assert.equal(builtZero.fallback.characterStorageId, '0');
    assert.ok(
        projectSnapshotToMirror({ revision: 1, chatId: 'uuid-alice-1', characterStorageId: '0' }, builtZero.fallback, builtZero.ctx),
        'character card literally named "0.png" must project cleanly',
    );

    // 5. CRITICAL NEGATIVE: Direct projectSnapshotToMirror MUST STILL reject string "0" colliding with "Alice" (no global numeric-string bypass!)
    assert.equal(
        projectSnapshotToMirror({ characterId: '0' }, { characterStorageId: 'Alice', chat: [{ mes: 'Alice' }] }),
        null,
        'non-index numeric character stem "0" MUST still collide with "Alice" in projectSnapshotToMirror',
    );
    assert.equal(
        projectSnapshotToMirror(
            { revision: 1, chatId: 'B', characterStorageId: 'Alice' },
            { characterId: '0', characterStorageId: 'Alice', chat: [{ mes: 'Alice' }] },
            { stableChatId: 'B', characterId: 'Alice' },
        ),
        null,
        'unnormalized string fallback.characterId:"0" vs characterStorageId:"Alice" MUST still fail direct validation',
    );
});

test('R12-04 (Item D): projectSnapshotToMirror rejects cross-field char/group chatKey & chatRef mismatches while keeping valid group/UUID coexistence', () => {
    // Repro 1: structured character chatKey vs foreign characterStorageId
    assert.equal(
        projectSnapshotToMirror({ chatKey: 'char:Alice:x' }, { characterStorageId: 'Bob', chat: [{ mes: 'Bob' }] }),
        null,
        'char:Alice:x MUST reject fallback characterStorageId:Bob',
    );
    // Repro 2: group chatRef vs foreign group_id
    assert.equal(
        projectSnapshotToMirror({ chatRef: { kind: 'group', chatId: 'B' } }, { group_id: 'A', chat: [{ mes: 'A' }] }),
        null,
        'group chatRef B MUST reject fallback group_id:A',
    );
    // Additional cross-field and kind-conflict checks
    assert.equal(
        projectSnapshotToMirror({ chatKey: 'char:Alice:x' }, { group_id: 'A', chat: [{ mes: 'A' }] }),
        null,
        'character chatKey MUST reject group_id (kind conflict)',
    );
    assert.equal(
        projectSnapshotToMirror({ chatKey: 'group:B' }, { group_id: 'A', chat: [{ mes: 'A' }] }),
        null,
        'group:B chatKey MUST reject fallback group_id:A',
    );
    assert.equal(
        projectSnapshotToMirror({ chatRef: { kind: 'character', characterId: 'Alice', fileName: 'x' } }, { characterStorageId: 'Bob', chat: [{ mes: 'Bob' }] }),
        null,
        'character chatRef Alice MUST reject fallback characterStorageId:Bob',
    );
    assert.equal(
        projectSnapshotToMirror({ chatKey: 'char:Alice:x', group_id: 'A' }, {}),
        null,
        'internal kind conflict (char chatKey + group_id) MUST return null',
    );

    // Positive contrasts: matching group chat with active speaker character AND UUID stableChatId + fileName coexistence still pass
    const validGroup = projectSnapshotToMirror(
        { chatRef: { kind: 'group', chatId: 'B' }, characterStorageId: 'Alice', revision: 2 },
        { group_id: 'B', characterStorageId: 'Alice', chat: [{ mes: 'group msg' }] },
        { stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' }, characterId: 'Alice' },
    );
    assert.ok(validGroup, 'valid group chat with matching group_id and active speaker must project');
    assert.deepEqual(validGroup.chat, [{ mes: 'group msg' }]);

    const validUuidChar = projectSnapshotToMirror(
        { revision: 3, chatId: 'uuid-char-1', characterStorageId: 'Alice' },
        { chatId: 'Alice - 2026', characterId: 0, characterStorageId: 'Alice', chat: [{ mes: 'char msg' }] },
        { stableChatId: 'uuid-char-1', chatRef: { kind: 'character', characterId: 'Alice', fileName: 'Alice - 2026.jsonl' }, characterId: 'Alice' },
    );
    assert.ok(validUuidChar, 'valid UUID stableChatId + character fileName coexistence must project');
});


test('R13-01 (R12-P1-01): pruning a single-discriminator raw DTO preserves projected chat variables across same-rev hydration and new script mounts', async () => {
    // 1. Direct unit reproduction of exact R12-P1-01 repro (sole raw-DTO field `presetVariables` pruned)
    const raw = {
        revision: 10,
        variables: { v: 10 },
        presetVariables: { p: 1 },
    };
    const pruned = /** @type {any} */ (pruneLatestMirrorForSameChatSwitch(raw, {
        presetChanged: true,
        charChanged: false,
        floorChanged: false,
        effectiveEpoch: 3,
    }));
    assert.ok(pruned);
    assert.equal(isRawSnapshotDtoPayload(pruned, false), false, 'pruned mirror MUST be canonical projected mirror, not ambiguous raw DTO');
    assert.deepEqual(pruned.variables, { chat: { v: 10 } }, 'pruned mirror MUST keep chat vars under variables.chat without preset leakage');
    assert.equal(pruned.presetVariables, undefined);

    const merged = /** @type {any} */ (mergeSameRevPendingScopeMirror(
        pruned,
        { revision: 10, presetVariables: { q: 1 } },
        { presetVars: true },
        3,
        { presetName: 'Q' },
    ));
    assert.equal(isRawSnapshotDtoPayload(merged, false), false);
    assert.deepEqual(merged.variables.chat, { v: 10 }, 'chat variables MUST remain exact { v: 10 }');
    assert.deepEqual(merged.variables.preset, { q: 1 }, 'preset variables MUST hydrate cleanly to { q: 1 }');

    // 2. Live Runtime + Controller + Prelude verification: raw DTO with ONLY `presetVariables` ->
    //    same-chat preset P -> Q switch (null snapshot) -> same-rev raw preset Q hydration -> new script mount!
    const store = {
        'global:': [
            makeScript({ id: 'g-r1301-old', scopeKind: 'global', ownerId: '', contentSha256: 'sha-1301-old', approvedSha256: 'sha-1301-old' }),
        ],
        'preset:P': [],
        'preset:Q': [
            makeScript({ id: 'p-r1301-q', scopeKind: 'preset', ownerId: 'Q', contentSha256: 'sha-1301-q', approvedSha256: 'sha-1301-q' }),
        ],
    };
    await withLiveScopedRuntimeHarness(store, async ({ runtime, mountedVms, flush }) => {
        const kOld = makeScriptKey('global', '', 'g-r1301-old');
        const kNew = makeScriptKey('preset', 'Q', 'p-r1301-q');

        await runtime.syncContext(
            { stableChatId: 'B', presetName: 'P' },
            { chatKey: 'B', presetName: 'P', revision: 10, contextEpoch: 2, variables: { v: 10 }, presetVariables: { p: 1 } },
            { epoch: 2 },
        );
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kOld).sandbox.getVariables({ type: 'chat' })), { v: 10 });
        assert.deepEqual(structuredClone(mountedVms.get(kOld).sandbox.getVariables({ type: 'preset' })), { p: 1 });

        // Switch Preset P -> Q with null snapshot (triggers pruneLatestMirrorForSameChatSwitch)
        await runtime.syncContext({ stableChatId: 'B', presetName: 'Q' }, null, { epoch: 3 });
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kOld).sandbox.getVariables({ type: 'chat' })), { v: 10 });
        assert.deepEqual(structuredClone(mountedVms.get(kNew).sandbox.getVariables({ type: 'chat' })), { v: 10 }, 'new preset Q script MUST inherit exact chat { v: 10 }');

        // Same-rev raw DTO hydration for Preset Q -> mount another script and check BOTH old and new!
        assert.equal(
            runtime.refreshMirror({ chatKey: 'B', presetName: 'Q', revision: 10, contextEpoch: 3, presetVariables: { q: 1 }, variables: { v: 999 } }, 3),
            true,
        );
        store['global:'].push(
            makeScript({ id: 'g-r1301-late', scopeKind: 'global', ownerId: '', contentSha256: 'sha-1301-late', approvedSha256: 'sha-1301-late' }),
        );
        await runtime.reconcileScope('global', '');
        await flush();
        const kLate = makeScriptKey('global', '', 'g-r1301-late');

        for (const [label, key] of [['old', kOld], ['preset Q', kNew], ['late mounted', kLate]]) {
            assert.deepEqual(structuredClone(mountedVms.get(key).sandbox.getVariables({ type: 'chat' })), { v: 10 }, `${label} script chat vars MUST stay { v: 10 }`);
            assert.deepEqual(structuredClone(mountedVms.get(key).sandbox.getVariables({ type: 'preset' })), { q: 1 }, `${label} script preset vars MUST be { q: 1 }`);
        }
    });
});

test('R13-02 (R12-P1-02 + R13-P1-01): cross-version Raw <-> Mirror & byScopeKey same-scope updates keep old and newly mounted scripts identical', async () => {
    const store = {
        'global:': [
            makeScript({ id: 'g-r1302-old', scopeKind: 'global', ownerId: '', contentSha256: 'sha-1302-old', approvedSha256: 'sha-1302-old' }),
        ],
    };
    await withLiveScopedRuntimeHarness(store, async ({ runtime, mountedVms, flush }) => {
        const kOld = makeScriptKey('global', '', 'g-r1302-old');

        // 1. Raw -> Mirror transition: start with rev 10 Raw DTO carrying global, preset & character vars!
        await runtime.syncContext(
            { stableChatId: 'B', presetName: 'P', characterId: 'Alice' },
            {
                chatKey: 'B', presetName: 'P', characterId: 'Alice', revision: 10, contextEpoch: 2,
                globalVariables: { g: 1 }, presetVariables: { p: 1 }, characterVariables: { c: 1 }, variables: { v: 10 },
            },
            { epoch: 2 },
        );
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kOld).sandbox.getVariables({ type: 'chat' })), { v: 10 });
        assert.deepEqual(structuredClone(mountedVms.get(kOld).sandbox.getVariables({ type: 'global' })), { g: 1 });
        assert.deepEqual(structuredClone(mountedVms.get(kOld).sandbox.getVariables({ type: 'preset' })), { p: 1 });
        assert.deepEqual(structuredClone(mountedVms.get(kOld).sandbox.getVariables({ type: 'character' })), { c: 1 });

        // Submit rev 11 Projected Mirror update (also carrying explicit byScopeKey for preset:P), then mount mid script!
        runtime.syncMirror({
            chatKey: 'B', presetName: 'P', characterId: 'Alice', revision: 11, contextEpoch: 2,
            variables: { chat: { v: 11 }, byScopeKey: { 'preset:P': { p: 11 }, 'character:Alice': { c: 11 } } },
        });
        store['global:'].push(
            makeScript({ id: 'g-r1302-mid', scopeKind: 'global', ownerId: '', contentSha256: 'sha-1302-mid', approvedSha256: 'sha-1302-mid' }),
        );
        await runtime.reconcileScope('global', '');
        await flush();
        const kMid = makeScriptKey('global', '', 'g-r1302-mid');

        // BOTH old and newly mounted scripts MUST read `{ v: 11 }` (NEVER `{ chat: { v: 11 } }`), `{ g: 1 }`, `{ p: 11 }`, `{ c: 11 }`!
        for (const [label, key] of [['old', kOld], ['mid', kMid]]) {
            assert.deepEqual(structuredClone(mountedVms.get(key).sandbox.getVariables({ type: 'chat' })), { v: 11 }, `${label} chat after Raw->Mirror`);
            assert.deepEqual(structuredClone(mountedVms.get(key).sandbox.getVariables({ type: 'global' })), { g: 1 }, `${label} global after Raw->Mirror`);
            assert.deepEqual(structuredClone(mountedVms.get(key).sandbox.getVariables({ type: 'preset' })), { p: 11 }, `${label} preset after byScopeKey`);
            assert.deepEqual(structuredClone(mountedVms.get(key).sandbox.getVariables({ type: 'character' })), { c: 11 }, `${label} character after byScopeKey`);
        }

        // 2. Same-scope direct Projected Mirror update (rev 12: preset -> { p: 2 }, character -> { c: 2 })
        //    MUST supersede prior byScopeKey['preset:P'] / byScopeKey['character:Alice'], followed by
        //    rev 13 Raw DTO updating chat & global (exact R13-P1-01 repro)!
        runtime.syncMirror({
            chatKey: 'B', presetName: 'P', characterId: 'Alice', revision: 12, contextEpoch: 2,
            variables: { chat: { v: 12 }, preset: { p: 2 }, character: { c: 2 } },
        });
        runtime.syncMirror({
            chatKey: 'B', presetName: 'P', characterId: 'Alice', revision: 13, contextEpoch: 2,
            globalVariables: { g: 3 }, variables: { v: 13 },
        });
        store['global:'].push(
            makeScript({ id: 'g-r1302-late', scopeKind: 'global', ownerId: '', contentSha256: 'sha-1302-late', approvedSha256: 'sha-1302-late' }),
        );
        await runtime.reconcileScope('global', '');
        await flush();
        const kLate = makeScriptKey('global', '', 'g-r1302-late');

        for (const [label, key] of [['old', kOld], ['mid', kMid], ['late', kLate]]) {
            assert.deepEqual(structuredClone(mountedVms.get(key).sandbox.getVariables({ type: 'chat' })), { v: 13 }, `${label} script chat vars MUST match after Mirror->Raw`);
            assert.deepEqual(structuredClone(mountedVms.get(key).sandbox.getVariables({ type: 'preset' })), { p: 2 }, `${label} script preset vars MUST stay { p: 2 } (never stale byScopeKey)`);
            assert.deepEqual(structuredClone(mountedVms.get(key).sandbox.getVariables({ type: 'character' })), { c: 2 }, `${label} script character vars MUST stay { c: 2 } (never stale byScopeKey)`);
            assert.deepEqual(structuredClone(mountedVms.get(key).sandbox.getVariables({ type: 'global' })), { g: 3 }, `${label} script global vars MUST update to { g: 3 }`);
        }
    });
});
