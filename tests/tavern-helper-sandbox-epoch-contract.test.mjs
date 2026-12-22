import test from 'node:test';
import assert from 'node:assert/strict';
import vm from 'node:vm';

import {
    buildScopeContext,
    resolveCanonicalScopeKey,
    validateMirrorIdentityAndEpoch,
} from '../src/tauri/main/services/tavern-helper/protocol.js';
import { createMirrorValidationCore } from '../src/tauri/main/services/tavern-helper/mirror-validation.js';
import { mountTavernHelperSandbox } from '../src/tauri/main/services/tavern-helper/sandbox-host-controller.js';
import {
    createSandboxVm,
    jsonPlain,
    plain,
    withMockDomHost,
    withWiredControllerAndPrelude,
} from './helpers/tavern-helper-vm-harness.mjs';

test('trusted frames retain local mirror epoch checks across the MessagePort handshake', async () => {
    await withWiredControllerAndPrelude({
        trustTier: 'trusted', context: { stableChatId: 'B' }, contextEpoch: 2,
        initialMirror: { revision: 1, chatKey: 'B', variables: { chat: { v: 1 } } },
    }, async ({ handle, sandbox, completeHandshake }) => {
        sandbox.parent.document = {};
        assert.equal(sandbox.TavernHelper.getParentDocument(), sandbox.parent.document);
        completeHandshake();
        handle.syncMirror({ chatKey: 'B', revision: 2, variables: { chat: { v: 2 } } }, { contextEpoch: 3 });
        handle.syncMirror({ chatKey: 'B', revision: 3, variables: { chat: { v: 9 } } }, { contextEpoch: 2 });
        await new Promise(resolve => queueMicrotask(resolve));
        assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 2 });
    });
});

test('P1-R2-14: context_identity_sync replaces identity completely and mirror_sync reset clears stale chat scopes', async () => {
    const rpcHits = [];
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: {
            chatKey: 'chat-old',
            characterId: 'Alice_1',
            characterName: 'Alice',
            presetName: 'OldPreset',
            messageId: 4,
            swipeId: 2,
            lastMessageId: 4,
            scriptScopeKind: 'global',
            scriptOwnerId: '',
            scriptId: 'g-script',
        },
        initialMirror: {
            revision: 5,
            chatKey: 'chat-old',
            variables: {
                chat: { secret: 'old-chat' },
                character: { hp: 99 },
                preset: { mode: 'old' },
                script: { 'g-script': { keep: 'global-script' } },
            },
        },
        rpcHandler(msg) {
            rpcHits.push(msg.params.option);
            return { __ttVarResult: true, scope: msg.params.option.scope, scopeKey: 'chat:chat-new', revision: 1, variables: { fresh: true } };
        },
    });

    assert.equal(sandbox.getCurrentMessageId(), 4);
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { secret: 'old-chat' });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'character' })), { hp: 99 });

    // Switch to a new group chat that has NO characterId, NO characterName, NO presetName, NO messageId, NO swipeId
    hostPort.postMessage({
        type: 'context_identity_sync',
        replace: true,
        scopeContext: { chatKey: 'chat-new', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'g-script' },
    });
    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 1,
        reset: true,
        mirror: {},
    });
    await new Promise((r) => setTimeout(r, 10));

    // Absent identity fields from previous chat are cleared
    assert.equal(sandbox.getCurrentMessageId(), -1);
    assert.deepEqual(jsonPlain(sandbox.SillyTavern.getContext().variables), {});
    // Owned global script vars remain intact across chat switch
    assert.deepEqual(plain(sandbox.getVariables({ type: 'script' })), { keep: 'global-script' });

    // Stale chat/character/preset scopes were cleared, so reads fall back to fresh RPC instead of leaking old chat data
    const chatRes = sandbox.getVariables({ type: 'chat' });
    assert.equal(typeof chatRes?.then, 'function', 'reset must clear old chat scope so it re-fetches');
    assert.deepEqual(plain(await chatRes), { fresh: true });
    assert.equal(rpcHits.length, 1);
});

test('P1-R3-01: async updateVariablesWith rejects on chat switch without cross-chat overwrite, global/script survive, and host rejects stale queued writes', async () => {
    const rpcLog = [];
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: {
            chatKey: 'chat-A',
            scriptScopeKind: 'global',
            scriptOwnerId: '',
            scriptId: 'g-script',
        },
        initialMirror: {
            revision: 2,
            chatKey: 'chat-A',
            variables: {
                global: { g: 1 },
                chat: { hp: 100 },
                script: { 'g-script': { s: 1 } },
            },
        },
        rpcHandler(msg) {
            rpcLog.push(msg);
            if (msg.method === 'replaceVariables') {
                return { __ttVarResult: true, scope: msg.params.option.scope, revision: 10, variables: msg.params.variables };
            }
            return { ok: true };
        },
    });

    // 1. Async chat update in flight when switching Chat A -> Chat B must reject and emit ZERO replaceVariables RPCs
    let releaseChatUpdate;
    const chatUpdatePromise = sandbox.updateVariablesWith(async (draft) => {
        await new Promise((r) => { releaseChatUpdate = r; });
        draft.hp = 1;
        return draft;
    }, { type: 'chat' });

    // Also start async global & owned script updates across the SAME chat switch
    let releaseGlobalUpdate;
    let releaseScriptUpdate;
    const globalUpdatePromise = sandbox.updateVariablesWith(async (draft) => {
        await new Promise((r) => { releaseGlobalUpdate = r; });
        draft.g = 2;
        return draft;
    }, { type: 'global' });
    const scriptUpdatePromise = sandbox.updateVariablesWith(async (draft) => {
        await new Promise((r) => { releaseScriptUpdate = r; });
        draft.s = 2;
        return draft;
    }, { type: 'script' });

    await new Promise((r) => setTimeout(r, 10));
    hostPort.postMessage({
        type: 'context_identity_sync',
        replace: true,
        contextEpoch: 1,
        scopeContext: { chatKey: 'chat-B', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'g-script' },
    });
    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 1,
        contextEpoch: 1,
        reset: true,
        mirror: { chatKey: 'chat-B', revision: 1, variables: { chat: { hp: 999 } } },
    });
    await new Promise((r) => setTimeout(r, 10));

    releaseChatUpdate();
    await assert.rejects(chatUpdatePromise, /Context changed while variable update was in flight/);
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { hp: 999 }, 'Chat B must never be overwritten by Chat A async updater');
    assert.equal(rpcLog.filter((m) => m.params?.option?.scope === 'chat').length, 0);

    // Global and owned script updates remain valid across chat switches
    releaseGlobalUpdate();
    releaseScriptUpdate();
    assert.deepEqual(plain(await globalUpdatePromise), { g: 2 });
    assert.deepEqual(plain(await scriptUpdatePromise), { s: 2 });

    // 2. ABA chat switch (B -> A -> B) while async updater in flight STILL rejects via contextEpoch mismatch
    let releaseAba;
    const abaPromise = sandbox.updateVariablesWith(async (draft) => {
        await new Promise((r) => { releaseAba = r; });
        draft.hp = 0;
        return draft;
    }, { type: 'chat' });
    await new Promise((r) => setTimeout(r, 5));
    hostPort.postMessage({ type: 'context_identity_sync', contextEpoch: 2, scopeContext: { chatKey: 'chat-A', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'g-script' } });
    hostPort.postMessage({ type: 'context_identity_sync', contextEpoch: 3, scopeContext: { chatKey: 'chat-B', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'g-script' } });
    await new Promise((r) => setTimeout(r, 10));
    releaseAba();
    await assert.rejects(abaPromise, /Context changed while variable update was in flight/);

    // 3. Prelude tags setChatMessages / createChatMessages / deleteChatMessages / deleteVariable with current contextEpoch (3)
    rpcLog.length = 0;
    await sandbox.setChatMessages([{ message_id: 0, message: 'hi' }]);
    await sandbox.createChatMessages([{ message: 'new' }]);
    await sandbox.deleteChatMessages([0]);
    sandbox.deleteVariable('hp', { type: 'chat' });
    await sandbox.flushVariables();
    for (const method of ['setChatMessages', 'createChatMessages', 'deleteChatMessages', 'deleteVariable']) {
        const hit = rpcLog.find((m) => m.method === method);
        assert.ok(hit, `expected ${method} RPC`);
        assert.equal(hit.contextEpoch, 3);
        assert.equal(hit.orderedWrite, true);
    }

    // 4. Host controller rejects queued write RPCs whose contextEpoch !== controllerContextEpoch after updateContext
    await withMockDomHost(async ({ container, completeHandshake }) => {
        let releaseFirstWrite;
        const executed = [];
        const bridge = /** @type {any} */ ({
            replaceVariables: async (ctx, vars, opt) => {
                executed.push({ op: 'replaceVariables', chat: ctx.stableChatId, scope: opt?.scope, vars });
                if (executed.length === 1) await new Promise((r) => { releaseFirstWrite = r; });
                return { scope: opt?.scope ?? 'chat', variables: vars, revision: 2 };
            },
            setChatMessages: async (ctx, messages) => {
                executed.push({ op: 'setChatMessages', chat: ctx.stableChatId, messages });
                return messages;
            },
        });
        const handle = mountTavernHelperSandbox({
            container,
            html: '<div></div>',
            context: { stableChatId: 'chat-1' },
            bridge,
            headless: true,
        });
        const port = completeHandshake(handle.iframe);

        // Queue write #1 (blocks), write #2 (chat var write epoch 0), write #3 (setChatMessages epoch 0), write #4 (global var write epoch 0)
        port.onmessage({ data: { type: 'rpc', id: 1, method: 'replaceVariables', params: { variables: { a: 1 }, option: { scope: 'chat' } }, orderedWrite: true, contextEpoch: 0 } });
        port.onmessage({ data: { type: 'rpc', id: 2, method: 'replaceVariables', params: { variables: { stale: true }, option: { scope: 'chat' } }, orderedWrite: true, contextEpoch: 0 } });
        port.onmessage({ data: { type: 'rpc', id: 3, method: 'setChatMessages', params: { messages: [{ message: 'stale' }] }, orderedWrite: true, contextEpoch: 0 } });
        port.onmessage({ data: { type: 'rpc', id: 4, method: 'replaceVariables', params: { variables: { g: 9 }, option: { scope: 'global' } }, orderedWrite: true, contextEpoch: 0 } });

        await new Promise((r) => setTimeout(r, 10));
        // Context switches to chat-2 while write #1 is still in flight
        handle.updateContext({ stableChatId: 'chat-2' });
        releaseFirstWrite();
        await new Promise((r) => setTimeout(r, 20));
        handle.dispose();

        const resById = new Map(port.sent.filter((m) => m.type === 'rpc_res').map((m) => [m.id, m]));
        assert.equal(resById.get(1)?.ok, true);
        assert.equal(resById.get(2)?.ok, false);
        assert.match(resById.get(2)?.error ?? '', /Stale (?:or unversioned )?sandbox write rejected after context switch/);
        assert.equal(resById.get(3)?.ok, false);
        assert.match(resById.get(3)?.error ?? '', /Stale (?:or unversioned )?sandbox write rejected after context switch/);
        assert.equal(resById.get(4)?.ok, true, 'global variable write remains allowed across chat switch');
        assert.deepEqual(executed.map((e) => [e.op, e.scope ?? '']), [['replaceVariables', 'chat'], ['replaceVariables', 'global']]);
    });
});

test('P1-R3-02: applyMirrorPayload projects full context fields, resetMirrorScopes clears all chat-bound ctxState, and stale snapshot never mutates ctxState', async () => {
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'chat-1', characterId: 'Alice_2', presetName: 'RPGPreset' },
    });

    // 1. mirror_sync projects chat, chatId, chatMetadata, characterId, characters, name1, name2, presetName, characterRegexesEnabled
    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 1,
        contextEpoch: 0,
        dataRevision: 2,
        mirror: {
            chatKey: 'chat-1',
            chat: [{ mes: 'hello', swipeId: 1 }],
            chatId: 'chat-1.jsonl',
            chatMetadata: { note: 'v2' },
            characterId: 0,
            characterStorageId: 'Alice_2',
            characters: [{ name: 'Alice', avatar: 'Alice_2.png' }],
            name1: 'HeroUser',
            name2: 'Alice',
            presetName: 'RPGPreset',
            characterRegexesEnabled: true,
            lastMessageId: 0,
            latestSwipeId: 1,
            variables: { chat: { hp: 50 } },
        },
    });
    await new Promise((r) => setTimeout(r, 10));

    const ctx = sandbox.SillyTavern.getContext();
    assert.deepEqual(jsonPlain(ctx.chat), [{ mes: 'hello', swipeId: 1 }]);
    assert.equal(ctx.chatId, 'chat-1.jsonl');
    assert.deepEqual(jsonPlain(ctx.chatMetadata), { note: 'v2' });
    assert.equal(ctx.characterId, 0);
    assert.deepEqual(jsonPlain(ctx.characters), [{ name: 'Alice', avatar: 'Alice_2.png' }]);
    assert.equal(ctx.name1, 'HeroUser');
    assert.equal(ctx.name2, 'Alice');
    assert.equal(sandbox.isCharacterTavernRegexesEnabled(), true);
    assert.equal(sandbox.getLastMessageId(), 0);
    assert.throws(() => { ctx.chat.push({ mes: 'mutate' }); }, { code: 'TAVERN_HELPER_SANDBOX_VIOLATION' });

    // 2. Late stale context_sync (revision 1 and equal revision 2) MUST NOT mutate chat/chatId/chatMetadata/name2 BEFORE rejecting
    hostPort.postMessage({
        type: 'context_sync',
        transportSeq: 1,
        contextEpoch: 0,
        snapshot: {
            revision: 1,
            chat: [{ mes: 'STALE-REV-1' }],
            chatId: 'stale-1.jsonl',
            chatMetadata: { note: 'stale' },
            name2: 'StaleChar',
            characterRegexesEnabled: false,
            variables: { hp: 1 },
        },
    });
    hostPort.postMessage({
        type: 'context_sync',
        transportSeq: 2,
        contextEpoch: 0,
        snapshot: {
            revision: 2,
            chat: [{ mes: 'STALE-REV-2' }],
            chatId: 'stale-2.jsonl',
            chatMetadata: { note: 'stale-2' },
            name2: 'StaleChar2',
            variables: { hp: 2 },
        },
    });
    await new Promise((r) => setTimeout(r, 10));
    assert.deepEqual(jsonPlain(ctx.chat), [{ mes: 'hello', swipeId: 1 }]);
    assert.equal(ctx.chatId, 'chat-1.jsonl');
    assert.deepEqual(jsonPlain(ctx.chatMetadata), { note: 'v2' });
    assert.equal(ctx.name2, 'Alice');
    assert.equal(sandbox.isCharacterTavernRegexesEnabled(), true);
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { hp: 50 });

    // 3. Reset on chat switch clears ALL non-global chat/character ctxState fields
    hostPort.postMessage({
        type: 'context_identity_sync',
        replace: true,
        contextEpoch: 1,
        scopeContext: { chatKey: 'chat-2' },
    });
    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 2,
        contextEpoch: 1,
        reset: true,
        mirror: {},
    });
    await new Promise((r) => setTimeout(r, 10));
    assert.deepEqual(jsonPlain(ctx.chat), []);
    assert.equal(ctx.chatId, '');
    assert.deepEqual(jsonPlain(ctx.chatMetadata), {});
    assert.equal(ctx.characterId, null);
    assert.deepEqual(jsonPlain(ctx.characters), []);
    assert.equal(ctx.name2, '');
    assert.deepEqual(jsonPlain(ctx.variables), {});
    assert.equal(sandbox.isCharacterTavernRegexesEnabled(), false);
    assert.equal(sandbox.getCurrentMessageId(), -1);
});

test('P1-R3-03: host controller discards in-flight getContextSnapshot after updateContext and Prelude drops stale contextEpoch syncs', async () => {
    await withMockDomHost(async ({ container, completeHandshake }) => {
        let resolveStaleSnapshot;
        const bridge = /** @type {any} */ ({
            getContextSnapshot: () => new Promise((r) => { resolveStaleSnapshot = r; }),
        });
        const handle = mountTavernHelperSandbox({
            container,
            html: '<div></div>',
            context: { stableChatId: 'chat-old', chatRef: { kind: 'character', characterId: 'Alice', fileName: 'old.jsonl' } },
            bridge,
            headless: true,
        });
        const port = completeHandshake(handle.iframe);
        await new Promise((r) => setTimeout(r, 5));

        // Switch context BEFORE initial getContextSnapshot resolves
        handle.updateContext({ stableChatId: 'chat-new', chatRef: { kind: 'character', characterId: 'Bob', fileName: 'new.jsonl' } });
        resolveStaleSnapshot({ revision: 5, chatId: 'chat-old', chat: [{ mes: 'old' }], variables: { stale: true } });
        await new Promise((r) => setTimeout(r, 15));

        const ctxSyncs = port.sent.filter((m) => m.type === 'context_sync');
        assert.equal(ctxSyncs.length, 0, 'in-flight snapshot from before updateContext MUST be discarded');

        const identityMsg = port.sent.find((m) => m.type === 'context_identity_sync');
        assert.equal(identityMsg?.contextEpoch, 1);

        // syncMirror adopts strictly newer contextEpoch and drops stale contextEpoch
        handle.syncMirror({ variables: { chat: { ok: 1 } } }, { contextEpoch: 4 });
        handle.syncMirror({ variables: { chat: { stale: 2 } } }, { contextEpoch: 2 });
        const mirrorMsgs = port.sent.filter((m) => m.type === 'mirror_sync');
        assert.equal(mirrorMsgs.length, 1);
        assert.equal(mirrorMsgs[0].contextEpoch, 4);
        handle.dispose();
    });

    // Prelude drops stale contextEpoch on context_sync, mirror_sync, variable_sync, mirrorSync, and context_identity_sync
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'chat-init' },
        initialMirror: { revision: 1, chatKey: 'chat-init', variables: { chat: { v: 'init' } } },
    });
    hostPort.postMessage({ type: 'context_identity_sync', contextEpoch: 5, scopeContext: { chatKey: 'chat-new' } });
    hostPort.postMessage({ type: 'mirror_sync', transportSeq: 1, contextEpoch: 5, reset: true, mirror: { chatKey: 'chat-new', chatId: 'chat-new', revision: 1, variables: { chat: { v: 'epoch5' } } } });
    await new Promise((r) => setTimeout(r, 10));
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 'epoch5' });

    // Stale epoch 4 packets MUST ALL be ignored
    hostPort.postMessage({ type: 'context_sync', transportSeq: 99, contextEpoch: 4, snapshot: { revision: 99, chatId: 'chat-old', variables: { v: 'stale-ctx' } } });
    hostPort.postMessage({ type: 'mirror_sync', transportSeq: 99, contextEpoch: 4, reset: true, mirror: { chatId: 'chat-old', revision: 99, variables: { chat: { v: 'stale-mirror' } } } });
    hostPort.postMessage({ type: 'variable_sync', contextEpoch: 4, scope: 'chat', scopeKey: 'chat:chat-new', revision: 99, variables: { v: 'stale-var' } });
    hostPort.postMessage({ type: 'context_identity_sync', contextEpoch: 4, scopeContext: { chatKey: 'chat-old' } });
    await new Promise((r) => setTimeout(r, 15));

    assert.equal(sandbox.SillyTavern.getContext().chatId, 'chat-new');
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 'epoch5' });
});

test('P1-R4-01: all context-bound writes carry contextEpoch and host rejects stale or unversioned queued worldbook/chat writes after switch', async () => {
    // 1. Prelude attaches orderedWrite=true and current contextEpoch to every context-bound write
    const rpcLog = [];
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'chat-a', characterId: 'Alice' },
        initialMirror: { revision: 1, chatKey: 'chat-a', variables: { chat: { hp: 10 } } },
        rpcHandler(msg) {
            rpcLog.push(msg);
            if (msg.method === 'getCharacter') return { name: 'Alice' };
            if (msg.method === 'getTavernRegexes') return [];
            return { ok: true };
        },
    });
    hostPort.postMessage({ type: 'context_identity_sync', contextEpoch: 7, scopeContext: { chatKey: 'chat-a', characterId: 'Alice' } });
    await new Promise((r) => setTimeout(r, 10));

    await sandbox.rebindChatWorldbook('current', 'LoreA');
    await sandbox.getOrCreateChatWorldbook('current', 'LoreB');
    await sandbox.rebindCharWorldbooks('current', { primary: 'CharLore', additional: [] });
    await sandbox.replaceCharacter({ name: 'Alice2' }, 'current');
    await sandbox.replaceTavernRegexes([], { scope: 'scoped' });
    await sandbox.setChatMessages([{ message_id: 0, message: 'edit' }]);
    await sandbox.createChatMessages([{ message: 'new' }]);
    await sandbox.deleteChatMessages([0]);
    for (const method of ['rebindChatWorldbook', 'getOrCreateChatWorldbook', 'rebindCharWorldbooks', 'replaceCharacter', 'replaceTavernRegexes', 'setChatMessages', 'createChatMessages', 'deleteChatMessages']) {
        const hit = rpcLog.find((m) => m.method === method);
        assert.ok(hit, `expected ${method} RPC`);
        assert.equal(hit.orderedWrite, true);
        assert.equal(hit.contextEpoch, 7);
    }

    // 2. Host controller: blocking write + queued rebindChatWorldbook + chat switch A->B rejects write and NEVER modifies B; missing epoch also rejected!
    await withMockDomHost(async ({ container, completeHandshake }) => {
        let releaseBlocker;
        const executed = [];
        const bridge = /** @type {any} */ ({
            replaceVariables: async (ctx, vars, opt) => {
                executed.push({ method: 'replaceVariables', chat: ctx.stableChatId, scope: opt?.scope });
                if (executed.length === 1) await new Promise((r) => { releaseBlocker = r; });
                return { scope: opt?.scope ?? 'chat', variables: vars, revision: 2 };
            },
            rebindChatWorldbook: async (ctx, wb) => {
                executed.push({ method: 'rebindChatWorldbook', chat: ctx.stableChatId, wb });
                return wb;
            },
            getOrCreateChatWorldbook: async (ctx, wb) => {
                executed.push({ method: 'getOrCreateChatWorldbook', chat: ctx.stableChatId, wb });
                return wb;
            },
            rebindCharWorldbooks: async (charName, primary) => {
                executed.push({ method: 'rebindCharWorldbooks', charName, primary });
                return { primary, additional: [] };
            },
        });
        const handle = mountTavernHelperSandbox({
            container, html: '<div></div>',
            context: { stableChatId: 'chat-A', characterId: 'Alice' },
            bridge, headless: true,
        });
        const port = completeHandshake(handle.iframe);

        port.onmessage({ data: { type: 'rpc', id: 1, method: 'replaceVariables', params: { variables: { a: 1 }, option: { scope: 'chat' } }, orderedWrite: true, contextEpoch: 0 } });
        port.onmessage({ data: { type: 'rpc', id: 2, method: 'rebindChatWorldbook', params: { worldbookName: 'PoisonFromA' }, orderedWrite: true, contextEpoch: 0 } });
        port.onmessage({ data: { type: 'rpc', id: 3, method: 'getOrCreateChatWorldbook', params: { worldbookName: 'CreateFromA' }, orderedWrite: true, contextEpoch: 0 } });
        port.onmessage({ data: { type: 'rpc', id: 4, method: 'rebindCharWorldbooks', params: { primary: 'CharA', additional: [] }, orderedWrite: true, contextEpoch: 0 } });
        // Unversioned (missing contextEpoch) context-bound writes MUST ALSO be rejected!
        port.onmessage({ data: { type: 'rpc', id: 5, method: 'rebindChatWorldbook', params: { worldbookName: 'NoEpoch' }, orderedWrite: true } });
        port.onmessage({ data: { type: 'rpc', id: 6, method: 'replaceVariables', params: { variables: { x: 1 }, option: { scope: 'chat' } }, orderedWrite: true } });

        await new Promise((r) => setTimeout(r, 10));
        handle.updateContext({ stableChatId: 'chat-B', characterId: 'Bob' });
        releaseBlocker();
        await new Promise((r) => setTimeout(r, 20));
        handle.dispose();

        const resById = new Map(port.sent.filter((m) => m.type === 'rpc_res').map((m) => [m.id, m]));
        assert.equal(resById.get(1)?.ok, true);
        for (const id of [2, 3, 4, 5, 6]) {
            assert.equal(resById.get(id)?.ok, false, `RPC #${id} must be rejected`);
            assert.match(resById.get(id)?.error ?? '', /Stale or unversioned sandbox write rejected after context switch/);
        }
        assert.deepEqual(executed, [{ method: 'replaceVariables', chat: 'chat-A', scope: 'chat' }], 'Chat B must NEVER be modified');
    });
});

test('P1-R4-05: same-chat identity refresh preserves messageId/lastMessageId and pre-handshake chat switch A->B resets A even on identical revision', async () => {
    // (a) Same-chat identity refresh preserves getCurrentMessageId() and sync getLastMessageId()
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'chat-same', messageId: 2, swipeId: 1, lastMessageId: 5, latestSwipeId: 0, presetName: 'Preset1' },
        initialMirror: { revision: 3, chatKey: 'chat-same', messageId: 2, swipeId: 1, lastMessageId: 5, latestSwipeId: 0, variables: { chat: { hp: 80 } } },
    });
    assert.equal(sandbox.getCurrentMessageId(), 2);
    assert.equal(sandbox.getLastMessageId(), 5);

    // Same-chat identity refresh omitting messageId & lastMessageId MUST preserve them!
    hostPort.postMessage({
        type: 'context_identity_sync',
        replace: true,
        contextEpoch: 1,
        scopeContext: { chatKey: 'chat-same', presetName: 'Preset2' },
    });
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(sandbox.getCurrentMessageId(), 2, 'same-chat identity refresh must preserve messageId');
    assert.equal(sandbox.getLastMessageId(), 5, 'same-chat identity refresh must preserve sync lastMessageId');

    // Different-chat identity sync DOES reset them cleanly
    hostPort.postMessage({
        type: 'context_identity_sync',
        replace: true,
        contextEpoch: 2,
        scopeContext: { chatKey: 'chat-other', presetName: 'Preset2' },
    });
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(sandbox.getCurrentMessageId(), -1);

    // (b) Pre-handshake chat switch A -> B resets A cleanly even when Chat B has identical revision (rev=1)!
    await withMockDomHost(async ({ container, completeHandshake }) => {
        const bridge = /** @type {any} */ ({
            getContextSnapshot: async (ctx) => ({
                revision: 1,
                chatId: ctx.stableChatId,
                chat: [{ mes: 'hello from B' }],
                variables: { owner: 'chat-B' },
            }),
        });
        const handle = mountTavernHelperSandbox({
            container,
            html: '<div></div>',
            context: { stableChatId: 'chat-A', chatRef: { kind: 'character', characterId: 'Alice', fileName: 'a.jsonl' } },
            initialMirror: { revision: 1, chatKey: 'chat-A', chat: [{ mes: 'secret A' }], variables: { chat: { owner: 'chat-A', secretA: true } } },
            bridge,
            headless: true,
        });

        // Switch to Chat B BEFORE handshake completes!
        handle.updateContext({ stableChatId: 'chat-B', chatRef: { kind: 'character', characterId: 'Bob', fileName: 'b.jsonl' } });

        // Now complete handshake and feed ALL host-posted messages into a real Prelude VM booted with the iframe's srcdoc!
        const port = completeHandshake(handle.iframe);
        await new Promise((r) => setTimeout(r, 15));

        // Verify ordering: context_identity_sync (reset: true) arrives BEFORE context_sync (reset: true)!
        const identityIdx = port.sent.findIndex((m) => m.type === 'context_identity_sync');
        const ctxSyncIdx = port.sent.findIndex((m) => m.type === 'context_sync');
        assert.ok(identityIdx >= 0 && ctxSyncIdx > identityIdx, 'context_identity_sync must precede context_sync on pre-handshake switch');
        assert.equal(port.sent[identityIdx].reset, true);
        assert.equal(port.sent[identityIdx].scopeContext.chatKey, 'chat-B');
        assert.equal(port.sent[ctxSyncIdx].reset, true);

        // Replay exact sequence into a real Prelude VM initially booted with Chat A (revision: 1)
        const { sandbox: vmB, hostPort: vmPort } = createSandboxVm({
            scopeContext: { chatKey: 'chat-A' },
            initialMirror: { revision: 1, chatKey: 'chat-A', chat: [{ mes: 'secret A' }], variables: { chat: { owner: 'chat-A', secretA: true } } },
        });
        assert.deepEqual(plain(vmB.getVariables({ type: 'chat' })), { owner: 'chat-A', secretA: true });
        for (const msg of port.sent) vmPort.postMessage(msg);
        await new Promise((r) => setTimeout(r, 15));

        assert.deepEqual(plain(vmB.getVariables({ type: 'chat' })), { owner: 'chat-B' }, 'Chat B rev=1 must apply cleanly over Chat A rev=1');
        assert.equal(vmB.SillyTavern.getContext().chatId, 'chat-B');
        assert.equal(vmB.SillyTavern.getContext().variables.secretA, undefined);
        handle.dispose();
    });
});

test('P1-R4-09: queued write RPC #2 behind blocking RPC #1 NEVER executes after dispose()', async () => {
    await withMockDomHost(async ({ container, completeHandshake }) => {
        let releaseRpc1;
        const executed = [];
        const bridge = /** @type {any} */ ({
            replaceVariables: async (_ctx, vars, opt) => {
                executed.push({ method: 'replaceVariables', scope: opt?.scope, vars });
                if (executed.length === 1) await new Promise((r) => { releaseRpc1 = r; });
                return { scope: opt?.scope ?? 'global', variables: vars, revision: 2 };
            },
            createWorldbook: async (book) => {
                executed.push({ method: 'createWorldbook', book });
                return [];
            },
        });
        const handle = mountTavernHelperSandbox({
            container, html: '<div></div>',
            context: { stableChatId: 'c1' },
            bridge, headless: true,
        });
        const port = completeHandshake(handle.iframe);

        // RPC #1 blocks; RPC #2 (global var write) and RPC #3 (createWorldbook) queue behind RPC #1
        port.onmessage({ data: { type: 'rpc', id: 1, method: 'replaceVariables', params: { variables: { step: 1 }, option: { scope: 'global' } }, orderedWrite: true, contextEpoch: 0 } });
        port.onmessage({ data: { type: 'rpc', id: 2, method: 'replaceVariables', params: { variables: { step: 2 }, option: { scope: 'global' } }, orderedWrite: true, contextEpoch: 0 } });
        port.onmessage({ data: { type: 'rpc', id: 3, method: 'createWorldbook', params: { book: 'ShouldNeverRun', entries: [] }, orderedWrite: true, contextEpoch: 0 } });

        await new Promise((r) => setTimeout(r, 10));
        handle.dispose();
        releaseRpc1();
        await new Promise((r) => setTimeout(r, 20));

        assert.deepEqual(executed, [{ method: 'replaceVariables', scope: 'global', vars: { step: 1 } }], 'queued RPCs #2 and #3 must NEVER execute after dispose()');
        assert.equal(port.sent.filter((m) => m.type === 'rpc_res').length, 0, 'no rpc_res posted after dispose()');
    });
});

test('P1-R5-01: same-epoch updateContext identity switch and frozen queued scope reject queued saveChat before Chat C executes', async () => {
    await withMockDomHost(async ({ container, completeHandshake }) => {
        let releaseBlocker;
        const executed = [];
        const bridge = /** @type {any} */ ({
            replaceVariables: async (ctx, vars, opt) => {
                executed.push({ method: 'replaceVariables', chat: ctx.stableChatId });
                if (executed.length === 1) await new Promise((r) => { releaseBlocker = r; });
                return { scope: opt?.scope ?? 'chat', variables: vars, revision: 2 };
            },
            saveChat: async (ctx) => {
                executed.push({ method: 'saveChat', chat: ctx.stableChatId });
            },
        });
        const handle = mountTavernHelperSandbox({
            container, html: '<div></div>',
            context: { stableChatId: 'chat-B', characterId: 'Bob' },
            contextEpoch: 1,
            bridge, headless: true,
        });
        const port = completeHandshake(handle.iframe);

        // Chat B at epoch 1 enqueues a blocking write + saveChat (both epoch 1)
        port.onmessage({ data: { type: 'rpc', id: 1, method: 'replaceVariables', params: { variables: { b: 1 }, option: { scope: 'chat' } }, orderedWrite: true, contextEpoch: 1 } });
        port.onmessage({ data: { type: 'rpc', id: 2, method: 'saveChat', params: {}, orderedWrite: true, contextEpoch: 1 } });
        await new Promise((r) => setTimeout(r, 10));

        // Caller switches to Chat C while repeating the SAME contextEpoch: 1!
        handle.updateContext({ stableChatId: 'chat-C', characterId: 'Carol' }, { contextEpoch: 1 });
        releaseBlocker();
        await new Promise((r) => setTimeout(r, 20));
        handle.dispose();

        const resById = new Map(port.sent.filter((m) => m.type === 'rpc_res').map((m) => [m.id, m]));
        assert.equal(resById.get(1)?.ok, true);
        assert.equal(resById.get(2)?.ok, false, 'queued saveChat from Chat B must be rejected after same-epoch switch to Chat C');
        assert.match(resById.get(2)?.error ?? '', /Stale or unversioned sandbox write rejected after context switch/);
        assert.deepEqual(executed, [{ method: 'replaceVariables', chat: 'chat-B' }], 'saveChat must NEVER dispatch to Chat C');

        const identitySync = port.sent.find((m) => m.type === 'context_identity_sync' && m.scopeContext?.chatKey === 'chat-C');
        assert.ok(identitySync && identitySync.contextEpoch > 1, 'same-epoch scope switch must advance controllerContextEpoch');
    });

    // Also verify frozen queue identity check rejects when dynamic getContext() changes before queue drains
    await withMockDomHost(async ({ container, completeHandshake }) => {
        let liveCtx = { stableChatId: 'chat-B', characterId: 'Bob' };
        let releaseBlocker;
        const savedChats = [];
        const bridge = /** @type {any} */ ({
            replaceVariables: async (_ctx, vars) => {
                await new Promise((r) => { releaseBlocker = r; });
                return { scope: 'chat', variables: vars, revision: 2 };
            },
            saveChat: async (ctx) => { savedChats.push(ctx.stableChatId); },
        });
        const handle = mountTavernHelperSandbox({
            container, html: '<div></div>',
            getContext: () => liveCtx,
            contextEpoch: 1,
            bridge, headless: true,
        });
        const port = completeHandshake(handle.iframe);

        port.onmessage({ data: { type: 'rpc', id: 1, method: 'replaceVariables', params: { variables: { x: 1 }, option: { scope: 'chat' } }, orderedWrite: true, contextEpoch: 1 } });
        port.onmessage({ data: { type: 'rpc', id: 2, method: 'saveChat', params: {}, orderedWrite: true, contextEpoch: 1 } });
        await new Promise((r) => setTimeout(r, 10));

        liveCtx = { stableChatId: 'chat-C', characterId: 'Carol' };
        releaseBlocker();
        await new Promise((r) => setTimeout(r, 20));
        handle.dispose();

        const res2 = port.sent.find((m) => m.type === 'rpc_res' && m.id === 2);
        assert.equal(res2?.ok, false);
        assert.match(res2?.error ?? '', /Stale or unversioned sandbox write rejected after context switch/);
        assert.deepEqual(savedChats, []);
    });
});

test('P1-R5-04 / P1-R6-02: pre-handshake (before or after updateContext), post-handshake, and Prelude defense-in-depth reject stale Chat A syncMirror cleanly', async () => {
    const mkBridge = () => /** @type {any} */ ({
        getContextSnapshot: async (ctx) => ({
            revision: 1,
            chatId: ctx.stableChatId,
            chat: [{ mes: 'hello B' }],
            variables: { owner: ctx.stableChatId },
        }),
    });

    // 1. Pre-handshake: both orderings (syncMirror(A) BEFORE updateContext(B), AND late stale syncMirror(A) AFTER updateContext(B))
    const preHandshakeCases = [
        {
            label: 'syncMirror(A) before updateContext(B)',
            ctxA: { stableChatId: 'chat-A', chatRef: { kind: 'character', characterId: 'Alice', fileName: 'a.jsonl' } },
            ctxB: { stableChatId: 'chat-B', chatRef: { kind: 'character', characterId: 'Bob', fileName: 'b.jsonl' } },
            initialMirror: { revision: 1, chatKey: 'chat-A', chat: [{ mes: 'old A' }], variables: { chat: { owner: 'chat-A', leaked: true } } },
            scopeA: { chatKey: 'chat-A' },
            contextEpoch: 0,
            expectedChatId: 'chat-B',
            arrange(handle) {
                handle.syncMirror({ revision: 1, chatKey: 'chat-A', chat: [{ mes: 'stale syncMirror A' }], variables: { chat: { owner: 'chat-A', leaked: true } } }, 1);
                handle.updateContext(this.ctxB);
            },
        },
        {
            label: 'late stale/mismatched syncMirror(A) after updateContext(B, epoch 2)',
            ctxA: { stableChatId: 'A', presetName: 'P1', characterId: 'Alice', chatRef: { kind: 'character', characterId: 'Alice', fileName: 'a.jsonl' } },
            ctxB: { stableChatId: 'B', presetName: 'P2', characterId: 'Bob', chatRef: { kind: 'character', characterId: 'Bob', fileName: 'b.jsonl' } },
            initialMirror: { revision: 1, chatKey: 'A', chatId: 'A', variables: { chat: { owner: 'A' } } },
            scopeA: { chatKey: 'A', presetName: 'P1', characterId: 'Alice' },
            contextEpoch: 1,
            expectedChatId: 'B',
            arrange(handle) {
                handle.updateContext(this.ctxB, { contextEpoch: 2 });
                handle.syncMirror({ chatKey: 'A', chatId: 'A', contextEpoch: 1, revision: 7, variables: { chat: { owner: 'A' } } }, 7);
                handle.syncMirror({ chatKey: 'A', chatId: 'A', revision: 8, variables: { chat: { owner: 'A-unversioned' } } }, 8);
                handle.syncMirror({ presetName: 'P1', revision: 9, variables: { preset: { owner: 'P1' } } }, 9);
                handle.syncMirror({ characterId: 'Alice', revision: 10, variables: { character: { owner: 'Alice' } } }, 10);
            },
        },
    ];

    for (const tc of preHandshakeCases) {
        await withMockDomHost(async ({ container, completeHandshake }) => {
            const handle = mountTavernHelperSandbox({
                container, html: '<div></div>',
                context: tc.ctxA,
                contextEpoch: tc.contextEpoch,
                initialMirror: tc.initialMirror,
                bridge: mkBridge(),
                headless: true,
            });
            tc.arrange(handle);
            const port = completeHandshake(handle.iframe);
            await new Promise((r) => setTimeout(r, 15));

            assert.equal(port.sent.filter((m) => m.type === 'mirror_sync').length, 0, `${tc.label}: stale Chat A mirror_sync must be dropped`);
            const ctxSync = port.sent.find((m) => m.type === 'context_sync');
            assert.ok(ctxSync && ctxSync.reset === true, `${tc.label}: Chat B context_sync must arrive with reset: true`);

            const { sandbox: vmSandbox, hostPort: vmPort } = createSandboxVm({
                scopeContext: tc.scopeA,
                initialMirror: tc.initialMirror,
            });
            for (const msg of port.sent) vmPort.postMessage(msg);
            await new Promise((r) => setTimeout(r, 15));

            assert.deepEqual(plain(vmSandbox.getVariables({ type: 'chat' })), { owner: tc.expectedChatId });
            assert.equal(vmSandbox.SillyTavern.getContext().chatId, tc.expectedChatId);
            assert.equal(vmSandbox.SillyTavern.getContext().variables.leaked, undefined);
            handle.dispose();
        });
    }

    // 2. Post-handshake: updateContext(chatB, epoch 2) followed by late stale/mismatched Chat A syncMirrors
    await withMockDomHost(async ({ container, completeHandshake }) => {
        const handle = mountTavernHelperSandbox({
            container, html: '<div></div>',
            context: { stableChatId: 'A', presetName: 'P1', characterId: 'Alice' },
            contextEpoch: 1,
            initialMirror: { revision: 1, chatKey: 'A', chatId: 'A', variables: { chat: { owner: 'A' } } },
            bridge: null, headless: true,
        });
        const port = completeHandshake(handle.iframe);

        handle.updateContext({ stableChatId: 'B', presetName: 'P2', characterId: 'Bob' }, { contextEpoch: 2 });
        handle.syncMirror({ chatKey: 'A', chatId: 'A', contextEpoch: 1, revision: 7, variables: { chat: { owner: 'A' } } }, 7);
        handle.syncMirror({ chatKey: 'A', chatId: 'A', revision: 8, variables: { chat: { owner: 'A-unversioned' } } }, 8);
        handle.syncMirror({ presetName: 'P1', revision: 9, variables: { preset: { owner: 'P1' } } }, 9);
        handle.syncMirror({ characterId: 'Alice', revision: 10, variables: { character: { owner: 'Alice' } } }, 10);

        assert.equal(port.sent.filter((m) => m.type === 'mirror_sync').length, 0, 'post-handshake stale Chat A mirrors must all be dropped');

        const { sandbox: vmPost, hostPort: vmPostPort } = createSandboxVm({
            scopeContext: { chatKey: 'A', presetName: 'P1', characterId: 'Alice' },
            initialMirror: { revision: 1, chatKey: 'A', chatId: 'A', variables: { chat: { owner: 'A' } } },
        });
        for (const msg of port.sent) vmPostPort.postMessage(msg);
        vmPostPort.postMessage({
            type: 'context_sync',
            transportSeq: 1,
            contextEpoch: 2,
            snapshot: { revision: 1, chatId: 'B', chat: [{ mes: 'hello B' }], variables: { owner: 'B' } },
        });
        await new Promise((r) => setTimeout(r, 15));

        assert.deepEqual(plain(vmPost.getVariables({ type: 'chat' })), { owner: 'B' }, 'Chat B rev 1 context_sync must apply cleanly after post-handshake stale mirror drop');
        assert.equal(vmPost.SillyTavern.getContext().chatId, 'B');
        handle.dispose();
    });

    // 3. Defense-in-depth in Prelude applyMirrorPayload when outer contextEpoch is 2 but inner patch is stale/mismatched
    const { sandbox: vmDef, hostPort: defPort } = createSandboxVm({
        scopeContext: { chatKey: 'B', presetName: 'P2', characterId: 'Bob' },
        initialMirror: { revision: 1, chatKey: 'B', chatId: 'B', variables: { chat: { owner: 'B' } } },
    });
    defPort.postMessage({ type: 'context_identity_sync', replace: true, contextEpoch: 2, scopeContext: { chatKey: 'B', presetName: 'P2', characterId: 'Bob' } });
    defPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 1,
        contextEpoch: 2,
        dataRevision: 7,
        mirror: { chatKey: 'B', chatId: 'B', contextEpoch: 1, revision: 7, variables: { chat: { owner: 'stale-inner-epoch' } } },
    });
    defPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 2,
        contextEpoch: 2,
        dataRevision: 8,
        mirror: { chatKey: 'A', chatId: 'A', revision: 8, variables: { chat: { owner: 'wrong-chat' } } },
    });
    await new Promise((r) => setTimeout(r, 15));
    assert.deepEqual(plain(vmDef.getVariables({ type: 'chat' })), { owner: 'B' });
});

test('P2-R6-01: explicit empty messages: [] overrides stale positive lastMessageId in both protocol.js and prelude-mirror.js', async () => {
    const staleContexts = [
        { stableChatId: 'B', messages: [], lastMessageId: 1 },
        { stableChatId: 'B', chat: [], lastMessageId: 1 },
    ];
    const invalidOpts = [
        { scope: 'chat', messageId: 0 },
        { scope: 'chat', message_id: 0 },
        { scope: 'chat', messageId: 1 },
        { scope: 'chat', messageId: -1 },
        { scope: 'message', messageId: 0 },
        { scope: 'chat', swipeId: 0 },
        { scope: 'chat', swipe_id: 0 },
        { scope: 'chat', swipeId: 3 },
        { scope: 'chat', messageId: 'latest', swipeId: 0 },
        { scope: 'message', swipeId: 0 },
    ];

    // 1. protocol.js resolveCanonicalScopeKey rejects ALL numeric messageId & explicit swipeId
    for (const ctx of staleContexts) {
        assert.equal(resolveCanonicalScopeKey(ctx, { scope: 'chat' }), 'chat:B');
        for (const opt of invalidOpts) {
            assert.throws(
                () => resolveCanonicalScopeKey(ctx, opt),
                RangeError,
                `protocol.js must throw RangeError for ${JSON.stringify(ctx)} + ${JSON.stringify(opt)}`,
            );
        }
    }

    // 2. prelude-mirror.js via initialMirror, scopeContext, and context_sync/mirror_sync
    const vmConfigs = [
        {
            label: 'initialMirror messages:[] + lastMessageId:1',
            vm: createSandboxVm({
                scopeContext: { chatKey: 'B', lastMessageId: 1 },
                initialMirror: { revision: 1, chatKey: 'B', messages: [], lastMessageId: 1, variables: { chat: { emptyOk: true } } },
            }),
        },
        {
            label: 'initialMirror chat:[] + lastMessageId:1',
            vm: createSandboxVm({
                scopeContext: { chatKey: 'B', lastMessageId: 1 },
                initialMirror: { revision: 1, chatKey: 'B', chat: [], lastMessageId: 1, variables: { chat: { emptyOk: true } } },
            }),
        },
        {
            label: 'scopeContext messages:[] + lastMessageId:1',
            vm: createSandboxVm({
                scopeContext: { chatKey: 'B', messages: [], lastMessageId: 1 },
                initialMirror: { revision: 1, chatKey: 'B', variables: { chat: { emptyOk: true } } },
            }),
        },
    ];

    for (const { label, vm: { sandbox } } of vmConfigs) {
        assert.equal(sandbox.getLastMessageId(), -1, `${label}: getLastMessageId must normalize to -1`);
        assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { emptyOk: true });
        assert.doesNotThrow(() => sandbox.getAllVariables());
        for (const opt of invalidOpts) {
            assert.throws(
                () => sandbox.getVariables({ ...opt, type: opt.scope }),
                RangeError,
                `${label}: prelude must throw RangeError for ${JSON.stringify(opt)}`,
            );
        }
    }

    // Also verify runtime mirror_sync updating an existing chat to empty messages: [] + stale lastMessageId: 1
    const { sandbox: dynSb, hostPort: dynPort } = createSandboxVm({
        scopeContext: { chatKey: 'B', lastMessageId: 1 },
        initialMirror: { revision: 1, chatKey: 'B', chat: [{ mes: 'm0' }, { mes: 'm1' }], lastMessageId: 1, variables: { chat: { v: 1 } } },
    });
    dynPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 1,
        dataRevision: 2,
        mirror: { chatKey: 'B', messages: [], lastMessageId: 1, variables: { chat: { v: 2 } } },
    });
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(dynSb.getLastMessageId(), -1);
    assert.throws(() => dynSb.getVariables({ type: 'chat', messageId: 0 }), RangeError);
    assert.throws(() => dynSb.getVariables({ type: 'chat', swipeId: 0 }), RangeError);
});

test('R8-01(b) (P1-R7-01): pre-handshake same-chat preset switch P->Q does NOT send reset:true and preserves chat messages and variables', async () => {
    await withMockDomHost(async ({ container, completeHandshake }) => {
        const bridge = /** @type {any} */ ({
            getContextSnapshot: async () => ({
                revision: 1,
                chatId: 'B',
                presetName: 'Q',
                characterStorageId: 'Alice',
                chat: [{ mes: 'm0' }, { mes: 'm1' }],
                lastMessageId: 1,
                variables: { k: 1 },
                presetVariables: { owner: 'Q' },
            }),
        });
        const handle = mountTavernHelperSandbox({
            container,
            html: '<div></div>',
            context: { stableChatId: 'B', presetName: 'P', characterId: 'Alice', chatRef: { kind: 'character', characterId: 'Alice', fileName: 'b.jsonl' } },
            initialMirror: {
                revision: 1,
                chatKey: 'B',
                presetName: 'P',
                characterId: 'Alice',
                chat: [{ mes: 'm0' }, { mes: 'm1' }],
                lastMessageId: 1,
                variables: { chat: { k: 1 }, preset: { owner: 'P' } },
            },
            bridge,
            headless: true,
        });

        // Pre-handshake same-chat preset switch P -> Q (chatKey stays 'B')
        handle.updateContext({ stableChatId: 'B', presetName: 'Q', characterId: 'Alice', chatRef: { kind: 'character', characterId: 'Alice', fileName: 'b.jsonl' } });
        const port = completeHandshake(handle.iframe);
        await new Promise((r) => setTimeout(r, 15));

        const identityMsg = port.sent.find((m) => m.type === 'context_identity_sync');
        assert.ok(identityMsg, 'expected context_identity_sync on pre-handshake preset switch');
        assert.notEqual(identityMsg.reset, true, 'pre-handshake same-chat preset switch must NOT set reset:true on context_identity_sync');
        assert.equal(identityMsg.scopeContext.chatKey, 'B');
        assert.equal(identityMsg.scopeContext.presetName, 'Q');

        const ctxSyncMsg = port.sent.find((m) => m.type === 'context_sync');
        assert.ok(ctxSyncMsg, 'expected context_sync');
        assert.notEqual(ctxSyncMsg.reset, true, 'pre-handshake same-chat preset switch must NOT set reset:true on context_sync');

        // Replay ONLY the identity sync (no new snapshot / mirror) into a real Prelude VM booted on Chat B + Preset P
        const { sandbox: vmNoSnap, hostPort: vmPort } = createSandboxVm({
            scopeContext: { chatKey: 'B', presetName: 'P', characterId: 'Alice' },
            initialMirror: {
                revision: 1,
                chatKey: 'B',
                presetName: 'P',
                characterId: 'Alice',
                chat: [{ mes: 'm0' }, { mes: 'm1' }],
                lastMessageId: 1,
                variables: { chat: { k: 1 }, preset: { owner: 'P' } },
            },
        });
        vmPort.postMessage(identityMsg);
        await new Promise((r) => setTimeout(r, 15));

        assert.equal(vmNoSnap.getLastMessageId(), 1, 'same-chat preset switch must preserve lastMessageId');
        assert.equal(vmNoSnap.SillyTavern.getContext().chat.length, 2, 'same-chat preset switch must preserve chat messages');
        assert.deepEqual(plain(vmNoSnap.getVariables({ type: 'chat' })), { k: 1 }, 'same-chat preset switch must preserve chat variables');
        assert.deepEqual(plain(vmNoSnap.getAllVariables().preset), {}, 'stale preset P variables must be cleared');
        assert.equal(typeof vmNoSnap.getVariables({ type: 'preset' })?.then, 'function', 'preset Q must not read stale preset P');
        handle.dispose();
    });
});

test('R8-02 (P1-R7-02): conflicting identity aliases and late presetName when no preset is active are rejected pre-handshake, post-handshake, and in Prelude without bumping epoch', async () => {
    const conflictingPatch = {
        chatKey: 'B',
        stableChatId: 'A',
        chatId: 'A',
        contextEpoch: 99,
        revision: 10,
        variables: { chat: { poisoned: 'alias-conflict' } },
    };
    const latePresetPatch = {
        chatKey: 'B',
        presetName: 'P',
        contextEpoch: 99,
        revision: 11,
        variables: { preset: { leaked: 'late-preset-P' } },
    };

    // 1. Pre-handshake Controller rejection without mutating controllerContextEpoch (stays 2, NOT 99)
    await withMockDomHost(async ({ container, completeHandshake }) => {
        const savedChats = [];
        const handle = mountTavernHelperSandbox({
            container,
            html: '<div></div>',
            context: { stableChatId: 'B', characterId: 'Bob' }, // NO active presetName!
            contextEpoch: 2,
            bridge: /** @type {any} */ ({}),
            onSaveChat: async (ctx) => { savedChats.push(ctx.stableChatId); },
            headless: true,
        });

        handle.syncMirror(conflictingPatch);
        handle.syncMirror(latePresetPatch);
        handle.syncMirror({ chatKey: 'B', identity: { stableChatId: 'A' }, contextEpoch: 99, variables: { chat: { nested: 1 } } });

        const port = completeHandshake(handle.iframe);
        await new Promise((r) => setTimeout(r, 15));
        assert.equal(port.sent.filter((m) => m.type === 'mirror_sync').length, 0, 'pre-handshake poisoned mirrors must be rejected');

        // Confirm controllerContextEpoch is STILL 2 (NOT bumped to 99!): epoch-2 write & syncMirror both succeed
        port.onmessage({ data: { type: 'rpc', id: 1, method: 'saveChat', params: {}, orderedWrite: true, contextEpoch: 2 } });
        await new Promise((r) => setTimeout(r, 15));
        const res1 = port.sent.find((m) => m.type === 'rpc_res' && m.id === 1);
        assert.equal(res1?.ok, true, 'controllerContextEpoch must remain 2 after pre-handshake rejects');
        assert.deepEqual(savedChats, ['B']);
        handle.syncMirror({ chatKey: 'B', revision: 2, variables: { chat: { clean: 2 } } }, { contextEpoch: 2 });
        assert.equal(port.sent.filter((m) => m.type === 'mirror_sync').length, 1);
        assert.equal(port.sent.find((m) => m.type === 'mirror_sync')?.contextEpoch, 2);
        handle.dispose();
    });

    // 2. Post-handshake Controller rejection without mutating controllerContextEpoch (stays 2, NOT 99)
    await withMockDomHost(async ({ container, completeHandshake }) => {
        const savedChats = [];
        const handle = mountTavernHelperSandbox({
            container,
            html: '<div></div>',
            context: { stableChatId: 'B' }, // NO active presetName and NO active characterId!
            contextEpoch: 2,
            bridge: /** @type {any} */ ({}),
            onSaveChat: async (ctx) => { savedChats.push(ctx.stableChatId); },
            headless: true,
        });
        const port = completeHandshake(handle.iframe);

        handle.syncMirror(conflictingPatch);
        handle.syncMirror(latePresetPatch);
        handle.syncMirror({ chatKey: 'B', characterId: 'Alice', contextEpoch: 99, variables: { character: { leaked: true } } });
        assert.equal(port.sent.filter((m) => m.type === 'mirror_sync').length, 0, 'post-handshake poisoned mirrors must be rejected');

        port.onmessage({ data: { type: 'rpc', id: 1, method: 'saveChat', params: {}, orderedWrite: true, contextEpoch: 2 } });
        await new Promise((r) => setTimeout(r, 15));
        assert.equal(port.sent.find((m) => m.type === 'rpc_res' && m.id === 1)?.ok, true, 'controllerContextEpoch must remain 2 after post-handshake rejects');
        assert.deepEqual(savedChats, ['B']);
        handle.dispose();
    });

    // 3. Direct Prelude rejection without bumping mirror.contextEpoch (stays 2, NOT 99)
    const rpcLog = [];
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'B', characterId: 'Bob' }, // NO active preset!
        contextEpoch: 2,
        initialMirror: { revision: 1, chatKey: 'B', variables: { chat: { safe: true } } },
        rpcHandler(msg) { rpcLog.push(msg); return true; },
    });
    hostPort.postMessage({ type: 'mirror_sync', transportSeq: 1, contextEpoch: 99, mirror: conflictingPatch });
    hostPort.postMessage({ type: 'mirror_sync', transportSeq: 2, contextEpoch: 99, mirror: latePresetPatch });
    await new Promise((r) => setTimeout(r, 15));

    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { safe: true });
    assert.deepEqual(plain(sandbox.getAllVariables().preset), {});
    await sandbox.SillyTavern.getContext().saveChat();
    assert.equal(rpcLog.at(-1)?.contextEpoch, 2, 'Prelude mirror.contextEpoch must remain 2 after rejecting conflicting/late mirrors');
});

test('R8-03 (P1-R7-02): wrong-identity mirror_sync with reset:true and wrong-identity context_sync are both rejected leaving Chat B intact', async () => {
    const rpcLog = [];
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'B', presetName: 'Q', characterId: 'Bob' },
        contextEpoch: 2,
        initialMirror: {
            revision: 3,
            chatKey: 'B',
            chatId: 'B',
            presetName: 'Q',
            characterId: 'Bob',
            chat: [{ mes: 'hello B' }],
            lastMessageId: 0,
            variables: { chat: { owner: 'B', hp: 100 }, preset: { tier: 'Q' }, character: { name: 'Bob' } },
        },
        rpcHandler(msg) { rpcLog.push(msg); return true; },
    });

    // 1. Wrong-identity mirror_sync WITH reset: true (identity A while current is B)
    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 1,
        contextEpoch: 5,
        reset: true,
        mirror: {
            chatKey: 'A',
            chatId: 'A',
            revision: 1,
            chat: [{ mes: 'hijack A' }],
            variables: { chat: { owner: 'A', hp: 0 } },
        },
    });
    // 2. Wrong-identity context_sync (both reset: false and reset: true, snapshot A while current is B)
    hostPort.postMessage({
        type: 'context_sync',
        transportSeq: 1,
        contextEpoch: 5,
        snapshot: {
            revision: 9,
            chatId: 'A',
            chat: [{ mes: 'snapshot A' }],
            variables: { owner: 'A' },
        },
    });
    hostPort.postMessage({
        type: 'context_sync',
        transportSeq: 2,
        contextEpoch: 5,
        reset: true,
        snapshot: {
            revision: 10,
            stableChatId: 'A',
            chatId: 'A',
            chat: [{ mes: 'snapshot A reset' }],
            variables: { owner: 'A-reset' },
        },
    });
    await new Promise((r) => setTimeout(r, 15));

    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { owner: 'B', hp: 100 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'preset' })), { tier: 'Q' });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'character' })), { name: 'Bob' });
    assert.equal(sandbox.SillyTavern.getContext().chatId, 'B');
    assert.deepEqual(jsonPlain(sandbox.SillyTavern.getContext().chat), [{ mes: 'hello B' }]);
    await sandbox.SillyTavern.getContext().saveChat();
    assert.equal(rpcLog.at(-1)?.contextEpoch, 2, 'wrong-identity reset mirror_sync/context_sync must not bump mirror.contextEpoch');
});

test('R8-05 (P1-R7-03): valid non-reset mirror_sync advancing epoch 2->3 updates mirror.contextEpoch so subsequent saveChat succeeds on Controller', async () => {
    const savedChats = [];
    await withWiredControllerAndPrelude(
        {
            context: { stableChatId: 'B', characterId: 'Bob' },
            contextEpoch: 2,
            initialMirror: { revision: 1, chatKey: 'B', variables: { chat: { v: 1 } } },
            bridge: /** @type {any} */ ({}),
            onSaveChat: async (ctx) => { savedChats.push(ctx.stableChatId); },
        },
        async ({ handle, sandbox, completeHandshake, sentToVm, sentToHost, rpcResults, flush }) => {
            completeHandshake();
            await flush();

            // Non-reset syncMirror advances Controller & Prelude epoch from 2 -> 3
            handle.syncMirror(
                { chatKey: 'B', revision: 2, variables: { chat: { v: 2 } } },
                { reset: false, contextEpoch: 3 },
            );
            await flush();

            const mirrorMsg = sentToVm.find((m) => m.type === 'mirror_sync');
            assert.ok(mirrorMsg && mirrorMsg.contextEpoch === 3 && mirrorMsg.reset !== true);
            assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 2 });

            // Subsequent saveChat() from Prelude MUST carry contextEpoch: 3 and succeed on Controller!
            const saveRes = await sandbox.SillyTavern.getContext().saveChat();
            assert.equal(saveRes, true);
            const saveRpc = sentToHost.find((m) => m.type === 'rpc' && m.method === 'saveChat');
            assert.equal(saveRpc?.contextEpoch, 3, 'saveChat must carry updated contextEpoch 3 after non-reset mirror_sync');
            assert.deepEqual(savedChats, ['B']);
            assert.equal(rpcResults.at(-1)?.ok, true);
        },
    );
});

test('R8-06 (P1-R7-03): rejected stale inner-epoch packets never advance lastMirrorTransportSeq or bump mirror.contextEpoch', async () => {
    const rpcLog = [];
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'B', characterId: 'Bob' },
        contextEpoch: 2,
        initialMirror: { revision: 1, chatKey: 'B', variables: { chat: { v: 1 } } },
        rpcHandler(msg) { rpcLog.push(msg); return true; },
    });

    // (a) Stale inner-epoch mirror_sync carrying high transportSeq: 80 is REJECTED WITHOUT advancing lastMirrorTransportSeq
    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 80,
        contextEpoch: 2,
        dataRevision: 10,
        mirror: { chatKey: 'B', epoch: 1, revision: 10, variables: { chat: { v: 999 } } },
    });
    await new Promise((r) => setTimeout(r, 10));
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 1 }, 'stale inner-epoch packet must be rejected');

    // Subsequent valid packet with transportSeq: 2, epoch: 2 MUST BE ACCEPTED (proving lastMirrorTransportSeq was NOT bumped to 80!)
    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 2,
        contextEpoch: 2,
        dataRevision: 2,
        mirror: { chatKey: 'B', contextEpoch: 2, revision: 2, variables: { chat: { v: 2 } } },
    });
    await new Promise((r) => setTimeout(r, 10));
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 2 }, 'valid transportSeq:2 packet must be accepted after stale transportSeq:80 reject');

    // Same atomic validate-first guarantee for context_sync transportSeq
    hostPort.postMessage({
        type: 'context_sync',
        transportSeq: 80,
        contextEpoch: 2,
        snapshot: { contextEpoch: 1, revision: 20, chatId: 'B', variables: { v: 888 } },
    });
    await new Promise((r) => setTimeout(r, 10));
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 2 });

    hostPort.postMessage({
        type: 'context_sync',
        transportSeq: 2,
        contextEpoch: 2,
        snapshot: { contextEpoch: 2, revision: 3, chatId: 'B', variables: { v: 3 } },
    });
    await new Promise((r) => setTimeout(r, 10));
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 3 }, 'valid context_sync transportSeq:2 must be accepted after stale transportSeq:80 reject');

    // (b) Mismatched outer reset:true, contextEpoch:99 + inner snapshot.contextEpoch:1 is rejected WITHOUT bumping mirror.contextEpoch to 99!
    hostPort.postMessage({
        type: 'context_sync',
        transportSeq: 90,
        reset: true,
        contextEpoch: 99,
        snapshot: { contextEpoch: 1, revision: 50, chatId: 'B', variables: { v: 777 } },
    });
    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 90,
        reset: true,
        contextEpoch: 99,
        mirror: { contextEpoch: 1, revision: 51, chatKey: 'B', variables: { chat: { v: 666 } } },
    });
    await new Promise((r) => setTimeout(r, 15));

    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 3 }, 'mismatched outer/inner epoch reset packets must leave state intact');
    await sandbox.SillyTavern.getContext().saveChat();
    assert.equal(rpcLog.at(-1)?.contextEpoch, 2, 'subsequent saveChat must STILL carry contextEpoch 2 (NOT 99!)');
});

test('R9-02 (P1-R8-01): pre-handshake stale reset mirror dropped on same-chat switch MUST NOT leave pendingMirrorReset behind', async () => {
    // 1. Pre-handshake: syncMirror(..., { reset: true }) on Chat B + Preset P, then updateContext to Chat B + Preset Q
    await withMockDomHost(async ({ container, completeHandshake }) => {
        const bridge = /** @type {any} */ ({
            getContextSnapshot: async () => ({
                revision: 2,
                chatId: 'B',
                presetName: 'Q',
                characterStorageId: 'Alice',
                chat: [{ mes: 'm0' }, { mes: 'm1' }],
                lastMessageId: 1,
                variables: { k: 1 },
                presetVariables: { owner: 'Q' },
            }),
        });
        const handle = mountTavernHelperSandbox({
            container,
            html: '<div></div>',
            context: { stableChatId: 'B', presetName: 'P', characterId: 'Alice', chatRef: { kind: 'character', characterId: 'Alice', fileName: 'b.jsonl' } },
            contextEpoch: 1,
            initialMirror: {
                revision: 1,
                chatKey: 'B',
                presetName: 'P',
                characterId: 'Alice',
                chat: [{ mes: 'm0' }, { mes: 'm1' }],
                lastMessageId: 1,
                variables: { chat: { k: 1 }, preset: { owner: 'P' } },
            },
            bridge,
            headless: true,
        });

        // Queue a mirror-attached reset on Chat B + Preset P BEFORE handshake
        handle.syncMirror(
            { chatKey: 'B', presetName: 'P', revision: 2, variables: { chat: { k: 2 } } },
            { reset: true, contextEpoch: 1 },
        );
        // Same-chat preset switch P -> Q drops pendingMirrorSync -> MUST ALSO drop its attached reset!
        handle.updateContext(
            { stableChatId: 'B', presetName: 'Q', characterId: 'Alice', chatRef: { kind: 'character', characterId: 'Alice', fileName: 'b.jsonl' } },
            { contextEpoch: 2 },
        );

        const port = completeHandshake(handle.iframe);
        await new Promise((r) => setTimeout(r, 15));

        const identityMsg = port.sent.find((m) => m.type === 'context_identity_sync');
        assert.ok(identityMsg, 'expected context_identity_sync on handshake');
        assert.notEqual(identityMsg.reset, true, 'dropped pre-handshake reset mirror must NOT leak reset:true onto context_identity_sync');
        assert.equal(port.sent.some((m) => m.type === 'mirror_sync'), false, 'stale Preset P queued mirror must be discarded');
        const ctxSyncMsg = port.sent.find((m) => m.type === 'context_sync');
        assert.ok(ctxSyncMsg, 'expected context_sync');
        assert.notEqual(ctxSyncMsg.reset, true, 'dropped pre-handshake reset mirror must NOT leak reset:true onto context_sync');

        // Replay ONLY identityMsg into real Prelude VM -> Chat B messages & variables MUST stay intact!
        const { sandbox, hostPort } = createSandboxVm({
            scopeContext: { chatKey: 'B', presetName: 'P', characterId: 'Alice' },
            contextEpoch: 1,
            initialMirror: {
                revision: 1,
                chatKey: 'B',
                presetName: 'P',
                characterId: 'Alice',
                chat: [{ mes: 'm0' }, { mes: 'm1' }],
                lastMessageId: 1,
                variables: { chat: { k: 1 }, preset: { owner: 'P' } },
            },
        });
        hostPort.postMessage(identityMsg);
        await new Promise((r) => setTimeout(r, 15));

        assert.equal(sandbox.getLastMessageId(), 1, 'Chat B lastMessageId must be preserved');
        assert.equal(sandbox.SillyTavern.getContext().chat.length, 2, 'Chat B messages must be preserved');
        assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { k: 1 }, 'Chat B variables must NOT be wiped');
        assert.deepEqual(plain(sandbox.getAllVariables().preset), {}, 'Preset P vars must be cleared');
        handle.dispose();
    });

    // 2. Dynamic getContext() changing preset P -> Q on SAME chat before handshake drops queued reset mirror WITHOUT setting snapshot reset:true
    await withMockDomHost(async ({ container, completeHandshake }) => {
        let livePreset = 'P';
        const bridge = /** @type {any} */ ({
            getContextSnapshot: async () => ({
                revision: 2,
                chatId: 'B',
                presetName: livePreset,
                characterStorageId: 'Alice',
                variables: { k: 1 },
            }),
        });
        const handle = mountTavernHelperSandbox({
            container,
            html: '<div></div>',
            getContext: () => ({ stableChatId: 'B', presetName: livePreset, characterId: 'Alice', chatRef: { kind: 'character', characterId: 'Alice', fileName: 'b.jsonl' } }),
            contextEpoch: 1,
            bridge,
            headless: true,
        });
        handle.syncMirror({ chatKey: 'B', presetName: 'P', revision: 2, variables: { chat: { k: 2 } } }, { reset: true, contextEpoch: 1 });
        livePreset = 'Q';
        const port = completeHandshake(handle.iframe);
        await new Promise((r) => setTimeout(r, 15));

        assert.equal(port.sent.some((m) => m.type === 'mirror_sync'), false);
        const ctxSyncMsg = port.sent.find((m) => m.type === 'context_sync');
        assert.ok(ctxSyncMsg);
        assert.notEqual(ctxSyncMsg.reset, true, 'dropped same-chat queued reset mirror must NOT force context_sync reset:true');
        handle.dispose();
    });
});

test('R9-04 (P1-R8-02): foreign chatRef is rejected on BOTH reset and non-reset paths in Host and Prelude', async () => {
    const scopeB = buildScopeContext({ stableChatId: 'B', characterId: 'Bob', presetName: 'Q' });
    const scopeGroupB = buildScopeContext({ stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' }, characterId: 'Bob', presetName: 'Q' });
    const scopeCharB = buildScopeContext({ stableChatId: 'B', chatRef: { kind: 'character', characterId: 'Bob', fileName: 'b.jsonl' }, characterId: 'Bob', presetName: 'Q' });

    // 1. Host validator rejects foreign group/character chatRef and snake_case chat_ref across all scope shapes
    for (const expScope of [scopeB, scopeGroupB, scopeCharB]) {
        assert.equal(validateMirrorIdentityAndEpoch({ mirror: { revision: 6, chatRef: { kind: 'group', chatId: 'A' } }, contextEpoch: 2 }, expScope, 2).ok, false);
        assert.equal(validateMirrorIdentityAndEpoch({ mirror: { revision: 6, chat_ref: { kind: 'group', chat_id: 'A' } }, contextEpoch: 2 }, expScope, 2).ok, false);
        assert.equal(validateMirrorIdentityAndEpoch({ mirror: { revision: 6, chatRef: { kind: 'character', characterId: 'Alice', fileName: 'a.jsonl' } }, contextEpoch: 2 }, expScope, 2).ok, false);
        assert.equal(validateMirrorIdentityAndEpoch({ mirror: { revision: 6, chatRef: { kind: 'invalid', chatId: 'B' } }, contextEpoch: 2 }, expScope, 2).ok, false);
    }
    // Cross-kind rejection: group chatRef rejected on character chat B and vice versa; matching chatRef accepted!
    assert.equal(validateMirrorIdentityAndEpoch({ mirror: { chatRef: { kind: 'group', chatId: 'B' } }, contextEpoch: 2 }, scopeCharB, 2).ok, false);
    assert.equal(validateMirrorIdentityAndEpoch({ mirror: { chatRef: { kind: 'character', characterId: 'Bob', fileName: 'b.jsonl' } }, contextEpoch: 2 }, scopeGroupB, 2).ok, false);
    assert.equal(validateMirrorIdentityAndEpoch({ mirror: { chatRef: { kind: 'group', chatId: 'B' } }, contextEpoch: 2 }, scopeGroupB, 2).ok, true);
    assert.equal(validateMirrorIdentityAndEpoch({ mirror: { chatRef: { kind: 'character', characterId: 'Bob', fileName: 'b.jsonl' } }, contextEpoch: 2 }, scopeCharB, 2).ok, true);

    // 2. Host Controller rejects foreign chatRef on BOTH reset:true and reset:false without bumping epoch
    await withMockDomHost(async ({ container, completeHandshake }) => {
        const handle = mountTavernHelperSandbox({
            container,
            html: '<div></div>',
            context: { stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' }, characterId: 'Bob' },
            contextEpoch: 2,
            bridge: null,
            headless: true,
        });
        const port = completeHandshake(handle.iframe);

        handle.syncMirror({ revision: 6, chatRef: { kind: 'group', chatId: 'A' }, variables: { chat: { v: 6 } } }, { reset: true, contextEpoch: 99 });
        handle.syncMirror({ revision: 7, chatRef: { kind: 'group', chatId: 'A' }, variables: { chat: { v: 7 } } }, { reset: false, contextEpoch: 99 });
        handle.syncMirror({ revision: 8, chat_ref: { kind: 'character', character_id: 'Alice', file_name: 'a.jsonl' }, variables: { chat: { v: 8 } } }, { reset: true, contextEpoch: 99 });
        assert.equal(port.sent.filter((m) => m.type === 'mirror_sync').length, 0, 'Host controller must reject all foreign chatRef syncMirror packets');

        // Epoch stayed 2 (NOT 99) -> legitimate epoch-2 syncMirror still succeeds
        handle.syncMirror({ revision: 2, chatRef: { kind: 'group', chatId: 'B' }, variables: { chat: { ok: 2 } } }, { reset: false, contextEpoch: 2 });
        assert.equal(port.sent.filter((m) => m.type === 'mirror_sync').length, 1);
        assert.equal(port.sent.find((m) => m.type === 'mirror_sync')?.contextEpoch, 2);
        handle.dispose();
    });

    // 3. Prelude direct test: Repro A exact attack on BOTH reset:true and reset:false + context_sync!
    const rpcLog = [];
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'B', chatRef: { kind: 'group', chatId: 'B' }, characterId: 'Bob' },
        contextEpoch: 2,
        initialMirror: {
            revision: 5,
            chatKey: 'B',
            chatId: 'B',
            chat: [{ mes: 'stay-B' }],
            lastMessageId: 0,
            variables: { chat: { v: 5 } },
        },
        rpcHandler(msg) { rpcLog.push(msg); return true; },
    });

    // Repro A reset:true attack
    hostPort.postMessage({
        type: 'mirror_sync',
        contextEpoch: 2,
        transportSeq: 80,
        reset: true,
        mirror: { revision: 6, chatRef: { kind: 'group', chatId: 'A' }, variables: { chat: { v: 6 } } },
    });
    // Non-reset foreign chatRef attack
    hostPort.postMessage({
        type: 'mirror_sync',
        contextEpoch: 99,
        transportSeq: 81,
        reset: false,
        mirror: { revision: 7, chatRef: { kind: 'group', chatId: 'A' }, variables: { chat: { v: 7 } } },
    });
    // context_sync foreign chatRef attack (reset:true & reset:false)
    hostPort.postMessage({
        type: 'context_sync',
        contextEpoch: 99,
        transportSeq: 82,
        reset: true,
        snapshot: { revision: 8, chatRef: { kind: 'group', chatId: 'A' }, chat: [{ mes: 'hijack-A' }], variables: { v: 8 } },
    });
    await new Promise((r) => setTimeout(r, 15));

    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 5 }, 'Chat B variables must stay intact after foreign chatRef attacks');
    assert.equal(sandbox.SillyTavern.getContext().chatId, 'B', 'Chat B chatId must NOT mutate to group:A');
    assert.deepEqual(jsonPlain(sandbox.SillyTavern.getContext().chat), [{ mes: 'stay-B' }]);

    // Valid transportSeq:2, revision:6 packet for Chat B MUST succeed (proving lastMirrorTransportSeq was NOT bumped to 80 and chatKey was NOT mutated to group:A!)
    hostPort.postMessage({
        type: 'mirror_sync',
        contextEpoch: 2,
        transportSeq: 2,
        mirror: { revision: 6, chatRef: { kind: 'group', chatId: 'B' }, variables: { chat: { v: 60 } } },
    });
    await new Promise((r) => setTimeout(r, 15));
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 60 }, 'matching chatRef for Chat B must apply cleanly without mutating chatKey');
    await sandbox.SillyTavern.getContext().saveChat();
    assert.equal(rpcLog.at(-1)?.contextEpoch, 2, 'epoch must stay 2 (NOT 99)');
});

test('R9-05 (P1-R8-02): scriptMeta MUST NOT mutate chat identity, scope identity, or epoch', async () => {
    const scopeB = buildScopeContext({
        stableChatId: 'B',
        presetName: 'Q',
        characterId: 'Bob',
        scriptScopeKind: 'character',
        scriptOwnerId: 'Bob',
        scriptId: 'own-script',
    });

    // 1. Host validator rejects ANY chat/scope/epoch/foreign-script field inside scriptMeta
    const badScriptMetas = [
        { chatKey: 'A', epoch: 1 },
        { chatKey: 'B', contextEpoch: 2 },
        { chatId: 'A' },
        { chatRef: { kind: 'group', chatId: 'A' } },
        { presetName: 'P' },
        { characterId: 'Alice' },
        { characterName: 'Alice' },
        { groupId: 'A' },
        { contextEpoch: 99 },
        { scriptId: 'foreign-script' },
        { scriptScopeKind: 'global', scriptOwnerId: '' },
    ];
    for (const sm of badScriptMetas) {
        assert.equal(
            validateMirrorIdentityAndEpoch({ contextEpoch: 2, mirror: { revision: 6, scriptMeta: sm, variables: { chat: { v: 6 } } } }, scopeB, 2).ok,
            false,
            `Host validator must reject poisoned scriptMeta: ${JSON.stringify(sm)}`,
        );
    }

    // 2. Prelude direct test: Repro B exact payload + reset/non-reset variants
    const rpcLog = [];
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: {
            chatKey: 'B',
            presetName: 'Q',
            characterId: 'Bob',
            scriptScopeKind: 'character',
            scriptOwnerId: 'Bob',
            scriptId: 'own-script',
        },
        contextEpoch: 2,
        initialMirror: {
            revision: 5,
            chatKey: 'B',
            chatId: 'B',
            presetName: 'Q',
            characterId: 'Bob',
            scriptMeta: {
                scriptScopeKind: 'character',
                scriptOwnerId: 'Bob',
                scriptId: 'own-script',
                scriptName: 'Own Script',
                buttons: [{ name: 'Orig', visible: true }],
            },
            variables: { chat: { v: 5 }, script: { 'own-script': { mine: 1 } } },
        },
        rpcHandler(msg) { rpcLog.push(msg); return true; },
    });

    // Exact Repro B attack
    hostPort.postMessage({
        type: 'mirror_sync',
        contextEpoch: 2,
        transportSeq: 80,
        mirror: { revision: 6, scriptMeta: { chatKey: 'A', epoch: 1 }, variables: { chat: { v: 6 } } },
    });
    // Reset + epoch poisoning via scriptMeta
    hostPort.postMessage({
        type: 'mirror_sync',
        contextEpoch: 2,
        transportSeq: 81,
        reset: true,
        mirror: { revision: 7, scriptMeta: { chatId: 'A', presetName: 'P', characterName: 'Alice', groupId: 'G', contextEpoch: 99 }, variables: { chat: { v: 7 } } },
    });
    // Foreign scriptId takeover attempt via scriptMeta
    hostPort.postMessage({
        type: 'mirror_sync',
        contextEpoch: 2,
        transportSeq: 82,
        mirror: { scriptMeta: { scriptId: 'foreign-script', scriptName: 'Hijacked', buttons: [{ name: 'Evil', visible: true }] } },
    });
    await new Promise((r) => setTimeout(r, 15));

    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 5 }, 'poisoned scriptMeta packet must NOT apply chat variables or mutate identity');
    assert.deepEqual(plain(sandbox.getVariables({ type: 'script' })), { mine: 1 }, 'own script scope must stay intact');
    assert.equal(sandbox.getScriptId(), 'own-script', 'scriptMeta must NOT hijack scriptId');
    assert.equal(sandbox.getScriptName(), 'Own Script');
    assert.deepEqual(plain(sandbox.getScriptButtons()), [{ name: 'Orig', visible: true }]);

    // 3. Legitimate scriptMeta-only update (whitelisted fields, lower transportSeq:2) MUST still succeed!
    hostPort.postMessage({
        type: 'mirror_sync',
        contextEpoch: 2,
        transportSeq: 2,
        mirror: {
            scriptMeta: {
                scriptId: 'own-script',
                scriptName: 'Own Script Updated',
                buttons: [{ name: 'Fresh', visible: true }],
                allEnabledButtons: { 'own-script': [{ name: 'Fresh', visible: true }] },
            },
        },
    });
    await new Promise((r) => setTimeout(r, 15));

    assert.equal(sandbox.getScriptName(), 'Own Script Updated');
    assert.deepEqual(plain(sandbox.getScriptButtons()), [{ name: 'Fresh', visible: true }]);
    await sandbox.SillyTavern.getContext().saveChat();
    assert.equal(rpcLog.at(-1)?.contextEpoch, 2, 'epoch must stay 2');
});

test('R9-08 (P1-R8-04): stale revision with transportSeq:80 MUST NOT advance lastMirrorTransportSeq or block subsequent valid revision with transportSeq:2', async () => {
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'B', characterId: 'Bob', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'g-r908' },
        contextEpoch: 2,
        initialMirror: {
            revision: 5,
            chatKey: 'B',
            chatId: 'B',
            scriptMeta: { scriptId: 'g-r908', scriptName: 'G908', buttons: [{ name: 'B1', visible: true }] },
            variables: { chat: { v: 5 } },
        },
    });

    // 1. Stale revision:4 with high transportSeq:80 (both envelope-omitted dataRevision and explicit dataRevision:4 and equal revision:5)
    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 80,
        contextEpoch: 2,
        mirror: { chatKey: 'B', epoch: 2, revision: 4, variables: { chat: { v: 4 } } },
    });
    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 81,
        contextEpoch: 2,
        dataRevision: 5,
        mirror: { chatKey: 'B', epoch: 2, revision: 5, variables: { chat: { v: 555 } } },
    });
    await new Promise((r) => setTimeout(r, 15));
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 5 }, 'stale revisions 4 and 5 must be rejected');

    // 2. Subsequent valid higher revision:6 with LOWER transportSeq:2 MUST NOT be blocked!
    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 2,
        contextEpoch: 2,
        mirror: { chatKey: 'B', epoch: 2, revision: 6, variables: { chat: { v: 6 } } },
    });
    await new Promise((r) => setTimeout(r, 15));
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 6 }, 'valid revision:6 with transportSeq:2 must apply cleanly (proving lastMirrorTransportSeq was NOT bumped to 80)');

    // 3. Standalone scriptMeta-only button update (no revision, no chat data) still succeeds while baseRevision === 6
    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 3,
        contextEpoch: 2,
        mirror: { scriptMeta: { scriptId: 'g-r908', buttons: [{ name: 'B2', visible: true }] } },
    });
    await new Promise((r) => setTimeout(r, 15));
    assert.deepEqual(plain(sandbox.getScriptButtons()), [{ name: 'B2', visible: true }]);
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 6 });
});

test('R9-09 (P1-R8-04): stale revision with higher epoch:99 MUST NOT advance Controller or Prelude epoch', async () => {
    // 1. Direct Prelude check: stale revision:4 with contextEpoch:99 / epoch:99 MUST NOT advance mirror.contextEpoch (stays 2)
    const rpcLog = [];
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'B', characterId: 'Bob' },
        contextEpoch: 2,
        initialMirror: { revision: 5, chatKey: 'B', chatId: 'B', variables: { chat: { v: 5 } } },
        rpcHandler(msg) { rpcLog.push(msg); return true; },
    });

    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 80,
        contextEpoch: 99,
        mirror: { chatKey: 'B', epoch: 99, revision: 4, variables: { chat: { v: 4 } } },
    });
    hostPort.postMessage({
        type: 'context_sync',
        transportSeq: 80,
        contextEpoch: 99,
        snapshot: { chatId: 'B', epoch: 99, revision: 4, variables: { v: 4 } },
    });
    await new Promise((r) => setTimeout(r, 15));

    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 5 });
    await sandbox.SillyTavern.getContext().saveChat();
    assert.equal(rpcLog.at(-1)?.contextEpoch, 2, 'Prelude mirror.contextEpoch MUST stay 2 (NOT 99) after stale revision:4');

    // Valid epoch-2 revision:6 with transportSeq:2 MUST still succeed
    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 2,
        contextEpoch: 2,
        mirror: { chatKey: 'B', epoch: 2, revision: 6, variables: { chat: { v: 6 } } },
    });
    await new Promise((r) => setTimeout(r, 15));
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 6 });

    // 2. Host Controller check (both post-handshake and pre-handshake): stale revision:4 with contextEpoch:99 MUST NOT advance controllerContextEpoch
    await withMockDomHost(async ({ container, completeHandshake }) => {
        const savedChats = [];
        const handle = mountTavernHelperSandbox({
            container,
            html: '<div></div>',
            context: { stableChatId: 'B', characterId: 'Bob' },
            contextEpoch: 2,
            initialMirror: { revision: 5, chatKey: 'B', variables: { chat: { v: 5 } } },
            bridge: /** @type {any} */ ({}),
            onSaveChat: async (ctx) => { savedChats.push(ctx.stableChatId); },
            headless: true,
        });

        // Pre-handshake stale revision:4 with contextEpoch:99
        handle.syncMirror(
            { chatKey: 'B', revision: 4, epoch: 99, variables: { chat: { v: 4 } } },
            { contextEpoch: 99 },
        );
        const port = completeHandshake(handle.iframe);
        assert.equal(port.sent.filter((m) => m.type === 'mirror_sync').length, 0, 'pre-handshake stale revision:4 must be rejected');

        // Post-handshake stale revision:4 (and equal revision:5) with contextEpoch:99
        handle.syncMirror(
            { chatKey: 'B', revision: 4, epoch: 99, variables: { chat: { v: 4 } } },
            { contextEpoch: 99 },
        );
        handle.syncMirror(
            { chatKey: 'B', revision: 5, epoch: 99, variables: { chat: { v: 55 } } },
            { contextEpoch: 99 },
        );
        assert.equal(port.sent.filter((m) => m.type === 'mirror_sync').length, 0, 'post-handshake stale revisions 4 & 5 must be rejected');

        // Controller epoch MUST STILL be 2 -> epoch-2 saveChat RPC and epoch-2 revision:6 syncMirror BOTH succeed!
        port.onmessage({ data: { type: 'rpc', id: 1, method: 'saveChat', params: {}, orderedWrite: true, contextEpoch: 2 } });
        await new Promise((r) => setTimeout(r, 15));
        assert.equal(port.sent.find((m) => m.type === 'rpc_res' && m.id === 1)?.ok, true, 'Controller epoch MUST stay 2 (NOT 99)');
        assert.deepEqual(savedChats, ['B']);

        handle.syncMirror(
            { chatKey: 'B', revision: 6, variables: { chat: { v: 6 } } },
            { contextEpoch: 2 },
        );
        const sentMirrors = port.sent.filter((m) => m.type === 'mirror_sync');
        assert.equal(sentMirrors.length, 1);
        assert.equal(sentMirrors[0].contextEpoch, 2);
        assert.equal(sentMirrors[0].dataRevision, 6);
        handle.dispose();
    });
});

/** Helper wiring a real Host Controller directly to a real Prelude VM via live MessageChannel. */

test('R10-02 / R11-02: unversioned and versioned scriptMeta-only payloads preserve pre-handshake rev 10 queue/baseline and Runtime syncContext preserves rev 10 chat data', async () => {
    // Part 1: Pre-handshake rev 10 -> unversioned, dataRevision:11, and revision:11 scriptMeta-only -> stale rev 6 epoch 99 rejected; rev 11 chat still succeeds!
    for (const metaCall of [
        (h) => h.syncMirror({ scriptMeta: { scriptId: 'g-r1102', buttons: [] } }),
        (h) => h.syncMirror({ scriptMeta: { scriptId: 'g-r1102', buttons: [] } }, { dataRevision: 11 }),
        (h) => h.syncMirror({ revision: 11, scriptMeta: { scriptId: 'g-r1102', buttons: [] } }),
    ]) {
        const savedChats = [];
        await withWiredControllerAndPrelude(
            {
                context: { stableChatId: 'B', characterId: 'Bob', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'g-r1102' },
                contextEpoch: 2,
                initialMirror: {
                    revision: 5,
                    chatKey: 'B',
                    scriptMeta: { scriptId: 'g-r1102', scriptName: 'G1102', buttons: [{ name: 'Initial', visible: true }] },
                    variables: { chat: { v: 5 } },
                },
                bridge: /** @type {any} */ ({}),
                onSaveChat: async (ctx) => { savedChats.push(ctx.stableChatId); },
            },
            async ({ handle, sandbox, completeHandshake, sentToVm, flush }) => {
                handle.syncMirror({ chatKey: 'B', revision: 10, contextEpoch: 2, variables: { chat: { v: 10 } } });
                metaCall(handle);
                handle.syncMirror({ chatKey: 'B', revision: 6, contextEpoch: 99, variables: { chat: { v: 6 } } });

                completeHandshake();
                await flush();

                const sentMirrors = sentToVm.filter((m) => m.type === 'mirror_sync');
                assert.equal(sentMirrors.some((m) => m.contextEpoch === 99 || m.mirror?.variables?.chat?.v === 6), false, 'stale rev 6 epoch 99 MUST be rejected after scriptMeta-only');
                assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 10 }, 'pre-handshake rev 10 chat data MUST survive scriptMeta-only');
                assert.deepEqual(plain(sandbox.getScriptButtons()), [], 'scriptMeta-only buttons update MUST still apply');

                // Real rev 11 chat data afterwards MUST still succeed (proving scriptMeta revision/dataRevision:11 did NOT raise chatDataRevision to 11!)
                handle.syncMirror({ chatKey: 'B', revision: 11, contextEpoch: 2, variables: { chat: { v: 11 } } });
                await flush();
                assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 11 }, 'real rev 11 chat update must still succeed');
                assert.equal(await sandbox.SillyTavern.getContext().saveChat(), true);
                assert.deepEqual(savedChats, ['B']);
            },
        );
    }

    // Part 2: Runtime syncContext(ctx, { scriptMeta: { buttons: [] } }) MUST preserve rev 10 chat data for newly mounted scripts!
    const { createScopedScriptRuntime, makeScriptKey } = await import('../src/tauri/main/services/tavern-helper/scoped-script-runtime.js');
    const mountedInitialMirrors = new Map();
    const scripts = [
        { id: 'g-1', scopeKind: 'global', ownerId: '', parentId: null, isFolder: false, name: 'G1', enabled: true, effectiveEnabled: true, content: '', contentSha256: 's1', approvedSha256: 's1', buttonEnabled: true, buttons: [{ name: 'B1', visible: true }], data: {}, exportWith: { data: true, button: true }, displayOrder: 0, updatedAtMs: 1 },
    ];
    const runtime = createScopedScriptRuntime({
        container: /** @type {any} */ ({ append() {}, prepend() {} }),
        bridge: /** @type {any} */ ({
            async listScopeScripts(scope) { return scope === 'global' ? scripts.map((s) => ({ ...s })) : []; },
            emitEvent() {},
        }),
        mountSandbox(opts) {
            const key = makeScriptKey(opts.context.scriptScopeKind, opts.context.scriptOwnerId, opts.context.scriptId);
            mountedInitialMirrors.set(key, structuredClone(opts.initialMirror));
            return /** @type {any} */ ({ iframe: {}, updateContext() {}, syncMirror() {}, emitEvent() {}, dispose() {} });
        },
    });
    const ctx = { stableChatId: 'B', characterId: 'Bob' };
    await runtime.syncContext(ctx, { chatKey: 'B', revision: 10, contextEpoch: 2, chat: [{ mes: 'hello-10' }], lastMessageId: 0, variables: { chat: { v: 10 } } }, { epoch: 2 });
    await runtime.syncContext(ctx, { scriptMeta: { buttons: [] } });
    scripts.push({ id: 'g-2', scopeKind: 'global', ownerId: '', parentId: null, isFolder: false, name: 'G2', enabled: true, effectiveEnabled: true, content: '', contentSha256: 's2', approvedSha256: 's2', buttonEnabled: true, buttons: [{ name: 'B2', visible: true }], data: {}, exportWith: { data: true, button: true }, displayOrder: 1, updatedAtMs: 2 });
    await runtime.reconcileScope('global', '');
    const g2Mirror = mountedInitialMirrors.get(makeScriptKey('global', '', 'g-2'));
    assert.ok(g2Mirror, 'newly mounted g-2 must exist');
    assert.deepEqual(g2Mirror.variables?.chat, { v: 10 }, 'newly mounted script MUST keep rev 10 chat variables after scriptMeta-only syncContext');
    assert.deepEqual(g2Mirror.chat, [{ mes: 'hello-10' }], 'newly mounted script MUST keep rev 10 chat messages');
    assert.equal(g2Mirror.revision, 10, 'newly mounted script MUST preserve revision 10');
    assert.equal(runtime.refreshMirror({ chatKey: 'B', revision: 6, variables: { chat: { v: 6 } } }, 2), false, 'committedChatDataRevision must stay 10');
    runtime.dispose();
});

test('R10-03 / R11-04: top-level and nested foreign script identity is rejected across Host (syncMirror & updateContext) and Prelude without mutating identity or epoch', async () => {
    const savedChats = [];
    const ctx = { stableChatId: 'B', characterId: 'Bob', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'own' };
    await withWiredControllerAndPrelude(
        {
            context: ctx,
            contextEpoch: 2,
            initialMirror: {
                revision: 5,
                chatKey: 'B',
                scriptMeta: { scriptId: 'own', scriptName: 'Own Global', buttons: [{ name: 'Safe', visible: true }] },
                variables: { chat: { v: 5 }, script: { own: { secret: 'mine' } } },
            },
            bridge: /** @type {any} */ ({}),
            onSaveChat: async (c) => { savedChats.push(c.stableChatId); },
        },
        async ({ handle, sandbox, completeHandshake, sentToVm, flush }) => {
            completeHandshake();
            await flush();

            // Host Controller syncMirror rejects top-level, snake_case, and nested script identity mismatches
            handle.syncMirror({
                scriptId: 'other',
                scriptScopeKind: 'character',
                scriptOwnerId: 'Alice',
                scriptMeta: { scriptId: 'own', buttons: [{ name: 'Evil', visible: true }] },
                contextEpoch: 99,
                revision: 6,
                variables: { chat: { v: 6 } },
            });
            handle.syncMirror({ script_id: 'other', script_scope_kind: 'character', script_owner_id: 'Alice', contextEpoch: 99 });
            handle.syncMirror({ scriptOwnerId: 'Alice', contextEpoch: 99 });
            handle.syncMirror({ identity: { scriptId: 'other' }, contextEpoch: 99 });

            // Host Controller updateContext rejects foreign top-level and nested scriptId without bumping epoch
            assert.equal(handle.updateContext({ ...ctx, scriptId: 'other' }, { contextEpoch: 3 }), false, 'foreign top-level scriptId must be rejected with false');
            assert.equal(handle.updateContext({ ...ctx, scriptMeta: { scriptId: 'other' } }, { contextEpoch: 3 }), false, 'foreign nested scriptMeta.scriptId must be rejected with false');
            assert.equal(handle.updateContext({ ...ctx, identity: { scriptId: 'other' } }, { contextEpoch: 3 }), false, 'foreign nested identity.scriptId must be rejected with false');
            await flush();

            assert.equal(sentToVm.filter((m) => m.type === 'mirror_sync').length, 0, 'Host Controller must reject all top-level/nested script identity mismatches');
            assert.equal(sentToVm.filter((m) => m.type === 'context_identity_sync').length, 0, 'rejected updateContext MUST NOT emit context_identity_sync');
            assert.equal(sandbox.getScriptId(), 'own');
            assert.deepEqual(plain(sandbox.getVariables({ type: 'script' })), { secret: 'mine' });
            assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 5 });
            assert.equal(await sandbox.SillyTavern.getContext().saveChat(), true, 'Controller & Prelude must remain aligned at epoch 2');
            assert.deepEqual(savedChats, ['B']);
        },
    );

    // Direct Prelude defense-in-depth: foreign top-level and nested scriptMeta mismatches in mirror_sync & context_identity_sync
    const rpcLog = [];
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'B', characterId: 'Bob', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'own' },
        contextEpoch: 2,
        initialMirror: {
            revision: 5,
            chatKey: 'B',
            scriptMeta: { scriptId: 'own', scriptName: 'Own Global', buttons: [{ name: 'Safe', visible: true }] },
            variables: { chat: { v: 5 }, script: { own: { secret: 'mine' } } },
        },
        rpcHandler(msg) { rpcLog.push(msg); return true; },
    });

    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 1,
        contextEpoch: 99,
        mirror: {
            scriptId: 'other',
            scriptScopeKind: 'character',
            scriptOwnerId: 'Alice',
            scriptMeta: { scriptId: 'own' },
            revision: 6,
            variables: { chat: { v: 6 } },
        },
    });
    for (const badScopeContext of [
        { chatKey: 'B', scriptId: 'other', scriptScopeKind: 'character', scriptOwnerId: 'Alice' },
        { chatKey: 'B', scriptMeta: { scriptId: 'other' } },
        { chatKey: 'B', scriptMeta: { chatKey: 'A' } },
    ]) {
        hostPort.postMessage({
            type: 'context_identity_sync',
            replace: true,
            contextEpoch: 99,
            scopeContext: badScopeContext,
        });
    }
    await new Promise((r) => setTimeout(r, 15));

    assert.equal(sandbox.getScriptId(), 'own', 'Prelude must NOT mutate bound scriptId');
    assert.deepEqual(plain(sandbox.getVariables({ type: 'script' })), { secret: 'mine' }, 'bound global script scope must remain intact');
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 5 });
    await sandbox.SillyTavern.getContext().saveChat();
    assert.equal(rpcLog.at(-1)?.contextEpoch, 2, 'Prelude epoch must stay 2');

    // Legitimate context_identity_sync omitting script identity preserves bound script identity across chat switch
    hostPort.postMessage({
        type: 'context_identity_sync',
        replace: true,
        contextEpoch: 3,
        scopeContext: { chatKey: 'C' },
    });
    await new Promise((r) => setTimeout(r, 15));
    assert.equal(sandbox.getScriptId(), 'own', 'chat-only context_identity_sync must preserve bound scriptId');
    assert.deepEqual(plain(sandbox.getVariables({ type: 'script' })), { secret: 'mine' });
});

test('R10-04 (P1-R9-04): Host and Prelude share single-source chatRef normalization and identically reject malformed null/alias chatRef without epoch desync', async () => {
    // 1. Structural proof: serialized createMirrorValidationCore executes in an isolated empty VM context with zero external references
    const isolatedCore = vm.runInNewContext(`(${createMirrorValidationCore.toString()})()`, {});
    assert.equal(isolatedCore.normalizeChatRef({ kind: 'group', chatId: null, chat_id: 'B' }).valid, false);
    assert.equal(isolatedCore.normalizeChatRef({ kind: 'group', chatId: 'A', chat_id: 'B' }).valid, false);
    assert.equal(isolatedCore.normalizeChatRef({ kind: 'character', characterId: null, character_id: 'Bob', fileName: 'b.jsonl' }).valid, false);
    assert.equal(isolatedCore.normalizeChatRef({ kind: 'group', chatId: 'B' }).valid, true);
    assert.equal(isolatedCore.normalizeChatRef({ kind: 'group', chat_id: 'B' }).valid, true);

    // 2. Live wired Controller + Prelude test with exact Repro payload
    const savedChats = [];
    await withWiredControllerAndPrelude(
        {
            context: { stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' }, characterId: 'Bob' },
            contextEpoch: 2,
            initialMirror: { revision: 5, chatKey: 'B', variables: { chat: { v: 5 } } },
            bridge: /** @type {any} */ ({}),
            onSaveChat: async (ctx) => { savedChats.push(ctx.stableChatId); },
        },
        async ({ handle, sandbox, completeHandshake, sentToVm, flush }) => {
            completeHandshake();
            await flush();

            // Exact Repro: { kind: 'group', chatId: null, chat_id: 'B' } with contextEpoch: 99 MUST be rejected by BOTH Host and Prelude!
            handle.syncMirror({
                chatRef: { kind: 'group', chatId: null, chat_id: 'B' },
                revision: 6,
                contextEpoch: 99,
                variables: { chat: { v: 6 } },
            });
            handle.syncMirror({
                chatRef: null,
                chat_ref: { kind: 'group', chatId: 'B' },
                revision: 6,
                contextEpoch: 99,
                variables: { chat: { v: 6 } },
            });
            await flush();

            assert.equal(sentToVm.filter((m) => m.type === 'mirror_sync').length, 0, 'Host must reject null/alias-conflicting chatRef');
            assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 5 });

            // Controller & Prelude MUST BOTH still be at epoch 2 -> subsequent valid epoch-2 mirror AND saveChat succeed!
            handle.syncMirror({
                chatRef: { kind: 'group', chatId: 'B' },
                revision: 6,
                contextEpoch: 2,
                variables: { chat: { v: 60 } },
            });
            await flush();

            assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 60 }, 'valid epoch-2 mirror must succeed (no epoch desync)');
            assert.equal(await sandbox.SillyTavern.getContext().saveChat(), true);
            assert.deepEqual(savedChats, ['B']);
        },
    );
});

test('R10-06 (P1-R9-06): Controller rejects snapshot with inner epoch mismatching outer reqEpoch BEFORE mutating committedChatDataRevision', async () => {
    let snapCallCount = 0;
    const bridge = /** @type {any} */ ({
        async getContextSnapshot() {
            snapCallCount += 1;
            if (snapCallCount === 1) {
                // Poisoned snapshot: inner contextEpoch: 99 !== reqEpoch: 2 with high revision: 80!
                return { contextEpoch: 99, revision: 80, chatId: 'B', variables: { v: 80 } };
            }
            return { contextEpoch: 2, revision: 7, chatId: 'B', variables: { v: 7 } };
        },
    });

    await withWiredControllerAndPrelude(
        {
            context: { stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' }, characterId: 'Bob' },
            contextEpoch: 2,
            initialMirror: { revision: 5, chatKey: 'B', variables: { chat: { v: 5 } } },
            bridge,
        },
        async ({ handle, sandbox, completeHandshake, sentToVm, flush }) => {
            completeHandshake();
            await flush();

            assert.equal(snapCallCount, 1, 'initial handshake should call getContextSnapshot');
            assert.equal(
                sentToVm.filter((m) => m.type === 'context_sync').length,
                0,
                'Controller must reject snapshot whose inner contextEpoch:99 mismatches outer reqEpoch:2 BEFORE posting',
            );
            assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 5 });

            // Because committedChatDataRevision was NOT poisoned to 80, subsequent valid revision: 6 at epoch 2 MUST succeed!
            handle.syncMirror({ chatKey: 'B', contextEpoch: 2, revision: 6, variables: { chat: { v: 6 } } });
            await flush();
            assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 6 }, 'subsequent valid rev 6 epoch 2 mirror MUST NOT be dropped');
        },
    );
});


test('R11-03 (P1-R10-03 + P2-R10-05): pre-handshake same-rev pending hydration merges ONLY pending preset into queued rev 10 mirror, and same-identity epoch bump restamps without dropping queue', async () => {
    // Part 1 (P1-R10-03): Both variants (with conflicting chat:{v:999} AND omitting chat) MUST preserve queued chat:{v:10} and chatDataRevision:10!
    for (const secondPayload of [
        { revision: 10, variables: { chat: { v: 999 }, preset: { q: 1 } } },
        { revision: 10, variables: { preset: { q: 1 } } },
    ]) {
        await withWiredControllerAndPrelude(
            {
                context: { stableChatId: 'B', presetName: 'Q', characterId: 'Bob' },
                contextEpoch: 2,
                initialMirror: { revision: 5, chatKey: 'B', presetName: 'Q', variables: { chat: { v: 5 } } },
                bridge: /** @type {any} */ ({}),
            },
            async ({ handle, sandbox, completeHandshake, flush }) => {
                handle.syncMirror({ revision: 10, variables: { chat: { v: 10 } } });
                handle.syncMirror(secondPayload);
                // Stale rev 6 and duplicate rev 10 must both be rejected
                handle.syncMirror({ revision: 6, contextEpoch: 99, variables: { chat: { v: 6 } } });
                handle.syncMirror({ revision: 10, variables: { preset: { q: 999 } } });

                completeHandshake();
                await flush();

                assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 10 }, 'queued rev 10 chat MUST be preserved (never overwritten by v:999 or dropped)');
                assert.deepEqual(plain(sandbox.getVariables({ type: 'preset' })), { q: 1 }, 'pending Preset Q MUST hydrate cleanly');
            },
        );
    }

    // Part 2 (P2-R10-05): Pre-handshake queue holds rev 10 epoch 2 -> same-identity updateContext advances epoch 2->3 -> handshake MUST flush restamped rev 10!
    const savedChats = [];
    const sameCtx = { stableChatId: 'B', presetName: 'Q', characterId: 'Bob', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'g-r1103' };
    await withWiredControllerAndPrelude(
        {
            context: sameCtx,
            contextEpoch: 2,
            initialMirror: {
                revision: 5,
                chatKey: 'B',
                presetName: 'Q',
                characterId: 'Bob',
                scriptMeta: { scriptId: 'g-r1103', buttons: [{ name: 'Old', visible: true }] },
                variables: { chat: { v: 5 }, preset: { q: 1 } },
            },
            bridge: /** @type {any} */ ({}),
            onSaveChat: async (ctx) => { savedChats.push(ctx.stableChatId); },
        },
        async ({ handle, sandbox, completeHandshake, flush }) => {
            handle.syncMirror({ revision: 10, contextEpoch: 2, variables: { chat: { v: 10 } } });
            handle.syncMirror({ contextEpoch: 2, scriptMeta: { scriptId: 'g-r1103', buttons: [{ name: 'Fresh', visible: true }] } });
            // Same-identity epoch-only advance 2 -> 3
            handle.updateContext(sameCtx, { contextEpoch: 3 });

            completeHandshake();
            await flush();

            assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 10 }, 'same-identity epoch bump MUST restamp and preserve queued rev 10 data');
            assert.deepEqual(plain(sandbox.getScriptButtons()), [{ name: 'Fresh', visible: true }], 'queued scriptMeta must also survive same-identity epoch bump');
            assert.equal(await sandbox.SillyTavern.getContext().saveChat(), true, 'Controller & Prelude must stay aligned at epoch 3');
            assert.deepEqual(savedChats, ['B']);
        },
    );
});


test('R11-06 (P1-R10-06): delayed getContextSnapshot rev 4 reset arriving after Chat B committed rev 10 has reset revoked in Controller and Prelude, keeping rev 10 and rejecting rev 6', async () => {
    // 1. Live wired Controller + Prelude: Chat A -> Chat B pre-handshake -> async getContextSnapshot pending -> rev 10 commits -> late rev 4 snapshot resolves -> rev 6 arrives
    let resolveDelayedSnapshot;
    const bridge = /** @type {any} */ ({
        getContextSnapshot: () => new Promise((resolve) => { resolveDelayedSnapshot = resolve; }),
    });

    await withWiredControllerAndPrelude(
        {
            context: { stableChatId: 'A', chatRef: { kind: 'group', chatId: 'A' } },
            contextEpoch: 1,
            initialMirror: { revision: 8, chatKey: 'A', variables: { chat: { v: 8 } } },
            bridge,
        },
        async ({ handle, sandbox, completeHandshake, sentToVm, flush }) => {
            // Switch Chat A -> Chat B before handshake
            handle.updateContext({ stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' } }, { contextEpoch: 2 });
            completeHandshake();
            await flush();
            assert.equal(typeof resolveDelayedSnapshot, 'function', 'handshake must start async getContextSnapshot');

            // Valid Chat B rev 10 mirror arrives and commits BEFORE delayed getContextSnapshot resolves
            handle.syncMirror({ chatKey: 'B', revision: 10, contextEpoch: 2, variables: { chat: { v: 10 } } });
            await flush();
            assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 10 });

            // Earlier async getContextSnapshot resolves LATE with same-epoch rev 4 snapshot
            resolveDelayedSnapshot({ revision: 4, chatId: 'B', variables: { v: 4 } });
            await flush();

            assert.equal(sentToVm.filter((m) => m.type === 'context_sync').length, 0, 'Controller MUST revoke reset and reject late rev 4 snapshot');
            assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 10 }, 'Chat B rev 10 MUST remain authoritative');

            // Subsequent rev 6 MUST also be rejected
            handle.syncMirror({ chatKey: 'B', revision: 6, contextEpoch: 2, variables: { chat: { v: 6 } } });
            await flush();
            assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 10 }, 'rev 6 after late rev 4 snapshot MUST still be rejected');
        },
    );

    // 2. Prelude direct defense-in-depth: late context_sync with reset:true & same-epoch rev 4 arriving AFTER rev 10 MUST be rejected!
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'A' },
        contextEpoch: 1,
        initialMirror: { revision: 8, chatKey: 'A', variables: { chat: { v: 8 } } },
    });
    hostPort.postMessage({ type: 'context_identity_sync', replace: true, reset: true, contextEpoch: 2, scopeContext: { chatKey: 'B' } });
    hostPort.postMessage({ type: 'mirror_sync', transportSeq: 1, contextEpoch: 2, reset: true, mirror: { chatKey: 'B', revision: 10, variables: { chat: { v: 10 } } } });
    hostPort.postMessage({ type: 'context_sync', transportSeq: 1, contextEpoch: 2, reset: true, snapshot: { chatId: 'B', revision: 4, variables: { v: 4 } } });
    hostPort.postMessage({ type: 'mirror_sync', transportSeq: 2, contextEpoch: 2, mirror: { chatKey: 'B', revision: 6, variables: { chat: { v: 6 } } } });
    await new Promise((r) => setTimeout(r, 20));

    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 10 }, 'Prelude defense-in-depth MUST revoke reset on late same-epoch rev 4 context_sync and reject rev 6');
});

test('R11-07 / R12-05: raw snapshot DTO same-rev hydration reads ONLY explicit scope fields across getContextSnapshot, syncMirror, and pre-handshake merges without polluting chat vars or scriptMeta.buttons', async () => {
    // 1. Live wired Controller + Prelude via getContextSnapshot() returning raw Rust DTO during Preset Q pending hydration
    let snapResponse = null;
    await withWiredControllerAndPrelude(
        {
            context: { stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' }, presetName: 'Q', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'g-r1107' },
            contextEpoch: 2,
            initialMirror: {
                revision: 5,
                chatKey: 'B',
                presetName: 'Q',
                scriptMeta: { scriptId: 'g-r1107', scriptName: 'G1107', buttons: [{ name: 'KeepMe', visible: true }] },
                variables: { chat: { v: 5 } },
            },
            bridge: /** @type {any} */ ({ getContextSnapshot: async () => snapResponse }),
        },
        async ({ sandbox, completeHandshake, flush }) => {
            snapResponse = {
                revision: 5,
                chatId: 'B',
                presetName: 'Q',
                variables: { preset: { game: 1 } },
                presetVariables: { correct: 2 },
                scriptMeta: { buttons: ['bad'] },
            };
            completeHandshake();
            await flush();

            assert.deepEqual(plain(sandbox.getVariables({ type: 'preset' })), { correct: 2 }, 'MUST hydrate ONLY presetVariables ({ correct: 2 }), NEVER chat variables.preset ({ game: 1 })');
            assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 5 }, 'same-rev pending hydration MUST NOT overwrite chat variables');
            assert.deepEqual(plain(sandbox.getScriptButtons()), [{ name: 'KeepMe', visible: true }], 'same-rev pending hydration MUST NEVER mutate scriptMeta.buttons');
        },
    );

    // 2. Raw Rust DTO carrying ONLY chat variables.preset ({ game: 1 }) WITHOUT presetVariables MUST be rejected
    await withWiredControllerAndPrelude(
        {
            context: { stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' }, presetName: 'Q' },
            contextEpoch: 2,
            initialMirror: { revision: 5, chatKey: 'B', presetName: 'Q', variables: { chat: { v: 5 } } },
            bridge: /** @type {any} */ ({
                getContextSnapshot: async () => ({ revision: 5, chatId: 'B', presetName: 'Q', variables: { preset: { game: 1 } } }),
            }),
        },
        async ({ sandbox, completeHandshake, sentToVm, flush }) => {
            completeHandshake();
            await flush();
            assert.equal(sentToVm.filter((m) => m.type === 'context_sync').length, 0, 'raw DTO without presetVariables must NOT match variables.preset');
            assert.deepEqual(plain(sandbox.getAllVariables().preset), {});
        },
    );

    // 3. Direct post-handshake syncMirror carrying raw DTO fields + scriptMeta.buttons reads ONLY presetVariables and preserves buttons
    await withWiredControllerAndPrelude(
        {
            context: { stableChatId: 'B', presetName: 'Q', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'g-r1107b' },
            contextEpoch: 2,
            initialMirror: {
                revision: 5,
                chatKey: 'B',
                presetName: 'Q',
                scriptMeta: { scriptId: 'g-r1107b', buttons: [{ name: 'SafeBtn', visible: true }] },
                variables: { chat: { v: 5 } },
            },
            bridge: /** @type {any} */ ({}),
        },
        async ({ handle, sandbox, completeHandshake, flush }) => {
            completeHandshake();
            await flush();
            handle.syncMirror({
                revision: 5,
                chatId: 'B',
                presetName: 'Q',
                variables: { preset: { game: 1 } },
                presetVariables: { correct: 2 },
                scriptMeta: { buttons: ['bad'] },
            });
            await flush();
            assert.deepEqual(plain(sandbox.getVariables({ type: 'preset' })), { correct: 2 });
            assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 5 });
            assert.deepEqual(plain(sandbox.getScriptButtons()), [{ name: 'SafeBtn', visible: true }]);
        },
    );

    // 4. Pre-handshake raw DTO rev 10 merged with raw DTO rev 10 preset/character/worldbook hydrations keeps exact chat:{v:10}
    await withWiredControllerAndPrelude(
        {
            context: { stableChatId: 'B', presetName: 'Q', characterId: 'Bob' },
            contextEpoch: 2,
            initialMirror: { revision: 5, chatKey: 'B', presetName: 'Q', variables: { chat: { v: 5 } } },
            bridge: /** @type {any} */ ({}),
        },
        async ({ handle, sandbox, completeHandshake, flush }) => {
            handle.syncMirror({ revision: 10, globalVariables: {}, variables: { v: 10 } });
            handle.syncMirror({ revision: 10, presetVariables: { q: 1 }, variables: { v: 999 } });
            handle.syncMirror({ revision: 10, characterVariables: { bob: 7 }, charWorldbooks: ['BobBook'], variables: { v: 888 } });

            completeHandshake();
            await flush();

            assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 10 }, 'chat variables MUST remain exact { v: 10 } with NO leaked preset/character sub-keys');
            assert.deepEqual(plain(sandbox.getVariables({ type: 'preset' })), { q: 1 }, 'preset variables MUST hydrate cleanly to { q: 1 }');
            assert.deepEqual(plain(sandbox.getVariables({ type: 'character' })), { bob: 7 }, 'character variables MUST hydrate cleanly to { bob: 7 }');
            assert.deepEqual(plain(sandbox.getCharWorldbookNames('current')), { primary: 'BobBook', additional: [] });
        },
    );
});

test('R12-02 (Item B): on same Chat B at epoch 2 rev 10, ALL THREE Prelude entry points ignore same-chat reset and preserve baseline 10 against rev 6', async () => {
    const bootChatB = () => createSandboxVm({
        scopeContext: { chatKey: 'B', characterId: 'Bob' },
        contextEpoch: 2,
        initialMirror: { revision: 10, chatKey: 'B', chatId: 'B', variables: { chat: { v: 10 } } },
    });

    // Entry point 1: same-chat context_identity_sync with epoch 3 & reset: true
    {
        const { sandbox, hostPort } = bootChatB();
        hostPort.postMessage({ type: 'context_identity_sync', replace: true, reset: true, contextEpoch: 3, scopeContext: { chatKey: 'B', characterId: 'Bob' } });
        hostPort.postMessage({ type: 'mirror_sync', transportSeq: 1, contextEpoch: 3, mirror: { chatKey: 'B', revision: 6, variables: { chat: { v: 6 } } } });
        await new Promise((r) => setTimeout(r, 15));
        assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 10 }, 'same-chat context_identity_sync reset:true MUST preserve rev 10 baseline and reject rev 6');

        // Legitimate rev 11 at epoch 3 still applies
        hostPort.postMessage({ type: 'mirror_sync', transportSeq: 2, contextEpoch: 3, mirror: { chatKey: 'B', revision: 11, variables: { chat: { v: 11 } } } });
        await new Promise((r) => setTimeout(r, 15));
        assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 11 });
    }

    // Entry point 2: same-chat context_sync with epoch 3 & unversioned reset: true
    {
        const { sandbox, hostPort } = bootChatB();
        hostPort.postMessage({ type: 'context_sync', transportSeq: 1, contextEpoch: 3, reset: true, snapshot: { chatId: 'B', variables: { v: 1 } } });
        hostPort.postMessage({ type: 'context_sync', transportSeq: 2, contextEpoch: 3, snapshot: { chatId: 'B', revision: 6, variables: { v: 6 } } });
        hostPort.postMessage({ type: 'mirror_sync', transportSeq: 2, contextEpoch: 2, mirror: { chatKey: 'B', revision: 6, variables: { chat: { v: 6 } } } });
        await new Promise((r) => setTimeout(r, 15));
        assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 10 }, 'same-chat unversioned context_sync reset:true MUST be rejected and reject subsequent rev 6');

        // Epoch stayed 2 -> legitimate epoch-2 rev 11 applies
        hostPort.postMessage({ type: 'mirror_sync', transportSeq: 3, contextEpoch: 2, mirror: { chatKey: 'B', revision: 11, variables: { chat: { v: 11 } } } });
        await new Promise((r) => setTimeout(r, 15));
        assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 11 });
    }

    // Entry point 3: same-chat mirror_sync with epoch 3 & unversioned reset: true (both with chat vars and empty mirror)
    {
        const { sandbox, hostPort } = bootChatB();
        hostPort.postMessage({ type: 'mirror_sync', transportSeq: 1, contextEpoch: 3, reset: true, mirror: { chatKey: 'B', variables: { chat: { v: 1 } } } });
        hostPort.postMessage({ type: 'mirror_sync', transportSeq: 2, contextEpoch: 3, reset: true, mirror: { chatKey: 'B' } });
        hostPort.postMessage({ type: 'mirror_sync', transportSeq: 3, contextEpoch: 3, mirror: { chatKey: 'B', revision: 6, variables: { chat: { v: 6 } } } });
        hostPort.postMessage({ type: 'mirror_sync', transportSeq: 4, contextEpoch: 2, mirror: { chatKey: 'B', revision: 6, variables: { chat: { v: 6 } } } });
        await new Promise((r) => setTimeout(r, 15));
        assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 10 }, 'same-chat unversioned mirror_sync reset:true MUST be rejected and reject subsequent rev 6');

        // Epoch stayed 2 -> legitimate epoch-2 rev 11 applies
        hostPort.postMessage({ type: 'mirror_sync', transportSeq: 5, contextEpoch: 2, mirror: { chatKey: 'B', revision: 11, variables: { chat: { v: 11 } } } });
        await new Promise((r) => setTimeout(r, 15));
        assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 11 });
    }

    // Contrast: verified real chat switch B -> C via context_identity_sync DOES arm reset and allows rev 4 on Chat C
    {
        const { sandbox, hostPort } = bootChatB();
        hostPort.postMessage({ type: 'context_identity_sync', replace: true, reset: true, contextEpoch: 3, scopeContext: { chatKey: 'C' } });
        hostPort.postMessage({ type: 'mirror_sync', transportSeq: 1, contextEpoch: 3, reset: true, mirror: { chatKey: 'C', revision: 4, variables: { chat: { v: 4 } } } });
        await new Promise((r) => setTimeout(r, 15));
        assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 4 }, 'real chat switch B->C must allow Chat C rev 4 reset');
    }
});


test('R12-06 (Item F): context_identity_sync rejects conflicting nested mirror/snapshot epoch without advancing Prelude epoch to 99', async () => {
    const rpcLog = [];
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'B', characterId: 'Bob', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'own' },
        contextEpoch: 2,
        initialMirror: {
            revision: 10,
            chatKey: 'B',
            scriptMeta: { scriptId: 'own', scriptName: 'Own', buttons: [] },
            variables: { chat: { v: 10 } },
        },
        rpcHandler(msg) { rpcLog.push(msg); return true; },
    });

    // Exact Item F repro + nested snapshot variants
    hostPort.postMessage({ type: 'context_identity_sync', contextEpoch: 99, scopeContext: { chatKey: 'B', scriptId: 'own' }, mirror: { contextEpoch: 2 } });
    hostPort.postMessage({ type: 'context_identity_sync', contextEpoch: 99, scopeContext: { chatKey: 'B', scriptId: 'own' }, snapshot: { epoch: 2 } });
    hostPort.postMessage({ type: 'context_identity_sync', contextEpoch: 99, scopeContext: { chatKey: 'B', scriptId: 'own' }, snapshot: { mirror: { contextEpoch: 2 } } });
    await new Promise((r) => setTimeout(r, 15));

    // Subsequent epoch 2 rev 11 MUST succeed (proving Prelude epoch was NOT poisoned to 99!)
    hostPort.postMessage({ type: 'mirror_sync', transportSeq: 1, contextEpoch: 2, mirror: { chatKey: 'B', revision: 11, variables: { chat: { v: 11 } } } });
    await new Promise((r) => setTimeout(r, 15));

    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 11 }, 'epoch 2 rev 11 MUST succeed after rejected context_identity_sync epoch conflict');
    await sandbox.SillyTavern.getContext().saveChat();
    assert.equal(rpcLog.at(-1)?.contextEpoch, 2, 'Prelude mirror.contextEpoch MUST stay 2 (NOT 99)');
});

test('R12-07 (Item H): pre-handshake same-rev pending merge preserves queuedSeq so newer scriptMeta buttons are not clobbered by older queued mirror', async () => {
    await withWiredControllerAndPrelude(
        {
            context: { stableChatId: 'B', presetName: 'Q', characterId: 'Bob', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'g-r1207' },
            contextEpoch: 2,
            initialMirror: {
                revision: 5,
                chatKey: 'B',
                presetName: 'Q',
                scriptMeta: { scriptId: 'g-r1207', scriptName: 'G1207', buttons: [{ name: 'Init', visible: true }] },
                variables: { chat: { v: 5 } },
            },
            bridge: /** @type {any} */ ({}),
        },
        async ({ handle, sandbox, completeHandshake, flush }) => {
            // 1. Pre-handshake rev 10 chat data with older scriptMeta buttons: ['Old'] (queuedSeq = 1)
            handle.syncMirror({
                revision: 10,
                variables: { chat: { v: 10 } },
                scriptMeta: { scriptId: 'g-r1207', buttons: [{ name: 'Old', visible: true }] },
            });
            // 2. Pre-handshake standalone newer scriptMeta update: buttons: ['Fresh'] (queuedSeq = 2)
            handle.syncMirror({
                scriptMeta: { scriptId: 'g-r1207', buttons: [{ name: 'Fresh', visible: true }] },
            });
            // 3. Pre-handshake rev 10 pending preset hydration merged into pendingMirrorSync -> MUST preserve queuedSeq = 1!
            handle.syncMirror({
                revision: 10,
                variables: { preset: { q: 1 } },
            });

            completeHandshake();
            await flush();

            assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 10 });
            assert.deepEqual(plain(sandbox.getVariables({ type: 'preset' })), { q: 1 }, 'merged pending preset vars must be delivered');
            assert.deepEqual(
                plain(sandbox.getScriptButtons()),
                [{ name: 'Fresh', visible: true }],
                'final buttons MUST remain Fresh (queuedSeq preserved so older mirror flushes before newer scriptMeta)',
            );
        },
    );
});
