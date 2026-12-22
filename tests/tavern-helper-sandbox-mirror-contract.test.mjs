import test from 'node:test';
import assert from 'node:assert/strict';

import {
    IFRAME_EVENTS,
    TAVERN_EVENTS,
    TAVERN_HELPER_SANDBOX_ATTR,
    TAVERN_SCRIPT_SANDBOX_ATTR,
    TAVERN_TRUSTED_SANDBOX_ATTR,
    dispatchHostToast,
    encodeScriptInstanceKey,
    resolveCanonicalScopeKey,
    sanitizeToastRequest,
} from '../src/tauri/main/services/tavern-helper/protocol.js';
import {
    buildOfflineImportMapTag,
} from '../src/tauri/main/services/tavern-helper/offline-libs.js';
import {
    buildTavernHelperSrcdoc,
} from '../src/tauri/main/services/tavern-helper/sandbox-prelude.js';
import { createSandboxRpcDispatcher } from '../src/tauri/main/services/tavern-helper/sandbox-rpc-dispatch.js';
import { mountTavernHelperSandbox } from '../src/tauri/main/services/tavern-helper/sandbox-host-controller.js';
import { installTavernHelperApi } from '../src/tauri/main/api/tavern-helper.js';
import {
    createSandboxVm,
    jsonPlain,
    plain,
    withMockDomHost,
    withWiredControllerAndPrelude,
} from './helpers/tavern-helper-vm-harness.mjs';

test('sandbox attributes strictly forbid allow-same-origin and srcdoc embeds offline importmap before prelude', () => {
    assert.ok(TAVERN_HELPER_SANDBOX_ATTR.includes('allow-scripts'));
    assert.ok(!/allow-same-origin/i.test(TAVERN_HELPER_SANDBOX_ATTR));
    assert.equal(TAVERN_SCRIPT_SANDBOX_ATTR, 'allow-scripts');

    const srcdoc = buildTavernHelperSrcdoc({
        html: '<div id="hud">hi</div><script type="module">import { z } from "zod";</script>',
        sessionNonce: 'abc123',
    });
    const importMapIdx = srcdoc.indexOf('<script type="importmap">');
    const offlineLibsIdx = srcdoc.indexOf('<script id="tt-th-offline-libs">');
    const preludeIdx = srcdoc.indexOf('<script id="tt-th-prelude">');
    const userScriptIdx = srcdoc.indexOf('<script type="module">');
    assert.ok(importMapIdx > -1 && offlineLibsIdx > importMapIdx && preludeIdx > offlineLibsIdx && userScriptIdx > preludeIdx);

    const mapTag = buildOfflineImportMapTag();
    assert.ok(mapTag.includes('"lodash"'));
    assert.ok(mapTag.includes('"yaml"'));
    assert.ok(mapTag.includes('"zod"'));
    assert.ok(mapTag.includes('"jquery"'));
    assert.ok(mapTag.includes('"dompurify"'));
    assert.ok(mapTag.includes('"toastr"'));
});

test('Local Sync Mirror supports 0ms synchronous reads, optimistic writes, async/sync updateVariablesWith, and rollback on RPC failure', async () => {
    let failWritesRemaining = 0;
    const rpcLog = [];
    const { sandbox } = createSandboxVm({
        initialMirror: {
            revision: 1,
            messageId: 1,
            lastMessageId: 2,
            scriptMeta: {
                scriptId: 'mvu-core',
                scriptName: 'MVU Core',
                buttons: [{ name: 'Status', visible: true }],
                allEnabledButtons: { 'mvu-core': [{ name: 'Status', visible: true }] },
            },
            variables: {
                global: { world: 'Edo' },
                preset: { tier: 'S' },
                character: { hp: 100 },
                chat: { gold: 10, bag: { sword: 1 } },
                messageById: {
                    '0': { turn: 'intro' },
                    '1': { mood: 'happy' },
                    '2': { stat_data: { hp: 80 } },
                },
                message: { stat_data: { hp: 80 } },
                script: { 'mvu-core': { counter: 5 } },
                extension: { 'ext.hud': { compact: true } },
            },
            worldbooks: {
                names: ['Chronicle', 'SideQuest'],
                globalNames: ['Chronicle'],
                charBooks: { primary: 'Chronicle', additional: ['SideQuest'] },
                chatBookName: 'ChatLore',
            },
        },
        rpcHandler(msg) {
            rpcLog.push(msg);
            if (failWritesRemaining > 0) {
                failWritesRemaining -= 1;
                throw new Error('SQLite disk full');
            }
            if (msg.method === 'replaceVariables') return msg.params.variables;
            if (msg.method === 'insertOrAssignVariables') return Object.assign({ gold: 10, bag: { sword: 1 } }, msg.params.variables);
            if (msg.method === 'insertVariables') return { gold: 10, bag: { sword: 1 }, bonus: 5 };
            if (msg.method === 'deleteVariable') return { gold: 10, bag: {} };
            return {};
        },
    });

    // 1. Synchronous reads across all 6+1 scopes and metadata (NO await!)
    assert.equal(sandbox.getCurrentMessageId(), 1);
    assert.equal(sandbox.getMessageId(), 1);
    assert.equal(sandbox.getLastMessageId(), 2);
    assert.equal(sandbox.getScriptId(), 'mvu-core');
    assert.equal(sandbox.getScriptName(), 'MVU Core');
    assert.equal(sandbox.getButtonEvent('Status'), 'script_button:mvu-core:Status');
    assert.deepEqual(plain(sandbox.getVariables({ type: 'global' })), { world: 'Edo' });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'preset' })), { tier: 'S' });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'character' })), { hp: 100 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { gold: 10, bag: { sword: 1 } });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'message', message_id: -2 })), { mood: 'happy' });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'message', message_id: 'latest' })), { stat_data: { hp: 80 } });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'script' })), { counter: 5 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'extension', extension_id: 'ext.hud' })), { compact: true });
    assert.deepEqual(plain(sandbox.getWorldbookNames()), ['Chronicle', 'SideQuest']);
    assert.deepEqual(plain(sandbox.getGlobalWorldbookNames()), ['Chronicle']);
    assert.deepEqual(plain(sandbox.getCharWorldbookNames('current')), { primary: 'Chronicle', additional: ['SideQuest'] });
    assert.equal(sandbox.getChatWorldbookName('current'), 'ChatLore');

    // Returned snapshot is a deep clone: mutating caller copy does not mutate mirror.
    const copy = sandbox.getVariables({ type: 'chat' });
    copy.gold = 9999;
    assert.equal(sandbox.getVariables({ type: 'chat' }).gold, 10);

    // 2. Optimistic insertVariables (does not overwrite existing keys) & deleteVariable return shape
    const afterInsert = sandbox.insertVariables({ gold: 999, bonus: 5 }, { type: 'chat' });
    assert.equal(afterInsert.gold, 10);
    assert.equal(afterInsert.bonus, 5);
    assert.equal(sandbox.getVariables({ type: 'chat' }).bonus, 5);

    const delRes = sandbox.deleteVariable('bag.sword', { type: 'chat' });
    assert.equal(delRes.delete_occurred, true);
    assert.deepEqual(plain(delRes.variables.bag), {});

    // 3. updateVariablesWith supports BOTH sync updater (sync return) and async updater (Promise return)
    const syncRes = sandbox.updateVariablesWith((v) => {
        v.gold += 7;
        return v;
    }, { type: 'chat' });
    assert.equal(syncRes.gold, 17);
    assert.equal(sandbox.getVariables({ type: 'chat' }).gold, 17);

    const asyncRes = await sandbox.updateVariablesWith(async (v) => {
        await Promise.resolve();
        v.gold += 3;
        return v;
    }, { type: 'chat' });
    assert.equal(asyncRes.gold, 20);
    await sandbox.flushVariables();
    assert.equal(sandbox.getVariables({ type: 'chat' }).gold, 20);

    // 4. Two back-to-back failing writes roll back to true last confirmed server state (20), NEVER failed write 1's optimistic state (777)!
    failWritesRemaining = 2;
    sandbox.replaceVariables({ gold: 777 }, { type: 'chat' });
    sandbox.replaceVariables({ gold: 888 }, { type: 'chat' });
    assert.equal(sandbox.getVariables({ type: 'chat' }).gold, 888);
    await sandbox.flushVariables();
    assert.equal(sandbox.getVariables({ type: 'chat' }).gold, 20, 'consecutive failed writes must roll back to last committed server state');
    assert.ok(rpcLog.every((m) => m.orderedWrite === true));
});

test('events enforce exact tavern_events/iframe_events values, eventMakeFirst/Last ordering, callable stop handles, and alias dedup', async () => {
    const { sandbox, hostPort } = createSandboxVm({
        rpcHandler: () => true,
    });

    assert.equal(sandbox.tavern_events.MESSAGE_RECEIVED, 'message_received');
    assert.equal(sandbox.tavern_events.CHAT_CHANGED, 'chat_id_changed');
    assert.equal(sandbox.tavern_events.GENERATION_AFTER_COMMANDS, 'GENERATION_AFTER_COMMANDS');
    assert.equal(sandbox.tavern_events.CHARACTER_DELETED, 'characterDeleted');
    assert.equal(sandbox.iframe_events.STREAM_TOKEN_RECEIVED_FULLY, 'js_stream_token_received_fully');
    assert.deepEqual(plain(sandbox.tavern_events), TAVERN_EVENTS);
    assert.deepEqual(plain(sandbox.iframe_events), IFRAME_EVENTS);

    const order = [];
    const h1 = sandbox.eventOn('custom_evt', () => order.push('normal'));
    sandbox.eventMakeFirst('custom_evt', () => order.push('first'));
    sandbox.eventMakeLast('custom_evt', () => order.push('last'));
    await sandbox.eventEmit('custom_evt');
    assert.deepEqual(order, ['first', 'normal', 'last']);

    // Callable stop handle works BOTH as `h1.stop()` and `h1()`.
    h1.stop();
    order.length = 0;
    await sandbox.eventEmit('custom_evt');
    assert.deepEqual(order, ['first', 'last']);

    // Host legacy uppercase event bridges to canonical lowercase `tavern_events` without duplicate calls.
    const hits = [];
    const sharedListener = (payload) => hits.push(payload);
    sandbox.eventOn(sandbox.tavern_events.MESSAGE_RECEIVED, sharedListener);
    sandbox.eventOn('MESSAGE_RECEIVED', sharedListener);
    hostPort.postMessage({ type: 'event', eventType: 'MESSAGE_RECEIVED', args: [42] });
    await new Promise((r) => setTimeout(r, 10));
    assert.deepEqual(hits, [42]);
});

test('offline built-in libraries (_, YAML, z/zod, DOMPurify) and Worldbook predicate deletion work with zero network', async () => {
    const deletedUids = [];
    const { sandbox, hostMessages } = createSandboxVm({
        rpcHandler(msg) {
            if (msg.method === 'getLorebookEntries') {
                return [
                    { uid: 1, comment: 'Keep', disabled: false },
                    { uid: 2, comment: 'DropMe', disabled: true },
                ];
            }
            if (msg.method === 'deleteLorebookEntries') {
                deletedUids.push(...msg.params.uids);
                return { deleted: msg.params.uids.length };
            }
            return {};
        },
    });

    // Lodash `_`
    const obj = { a: { b: [{ c: 1 }] } };
    assert.equal(sandbox._.get(obj, 'a.b[0].c'), 1);
    sandbox._.set(obj, 'a.b[0].d', 2);
    assert.equal(obj.a.b[0].d, 2);
    assert.equal(sandbox._.unset(obj, 'a.b[0].c'), true);
    assert.equal(sandbox._.has(obj, 'a.b[0].c'), false);

    // YAML parse & quoted stringify
    const yamlStr = sandbox.YAML.stringify({ 体力: '100/100', items: ['剑', 2] }, { defaultStringType: 'QUOTE_DOUBLE' });
    assert.ok(yamlStr.includes('体力: "100/100"'));
    const parsedYaml = sandbox.YAML.parse(yamlStr);
    assert.equal(parsedYaml.体力, '100/100');
    assert.deepEqual(plain(parsedYaml.items), ['剑', 2]);

    // Zod schema validation (MVU style)
    const schema = sandbox.z.object({
        hp: sandbox.z.coerce.number().int().min(0).max(100),
        mood: sandbox.z.enum(['calm', 'happy']).default('calm'),
    });
    assert.deepEqual(plain(schema.parse({ hp: '75' })), { hp: 75, mood: 'calm' });
    const bad = schema.safeParse({ hp: 999 });
    assert.equal(bad.success, false);
    assert.ok(bad.error instanceof sandbox.z.ZodError);

    // toastr forwards over MessagePort
    sandbox.toastr.success('Saved!', 'MVU');
    await new Promise((r) => setTimeout(r, 5));
    assert.ok(hostMessages.some((m) => m.type === 'toast' && m.level === 'success' && m.message === 'Saved!'));

    // Worldbook v4 deleteWorldbookEntries accepts a predicate function
    const delRes = await sandbox.deleteWorldbookEntries('Chronicle', (e) => e.disabled);
    assert.equal(delRes.deleted, 1);
    assert.deepEqual(deletedUids, [2]);

    // DOM escape traps throw TavernHelperSandboxViolationError
    assert.throws(() => sandbox.TavernHelper.injectDom(), { code: 'TAVERN_HELPER_SANDBOX_VIOLATION' });
    assert.throws(() => sandbox.TavernHelper.getParentDocument(), { code: 'TAVERN_HELPER_SANDBOX_VIOLATION' });
});

test('non-last floor default message read resolves floor own messageId synchronously and full snapshot hydrates all scopes', async () => {
    const rpcCalls = [];
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: {
            chatKey: 'chat-alpha',
            presetName: 'MainPreset',
            characterId: 'Alice.png',
            characterName: 'Alice',
            messageId: 1,
            swipeId: 0,
            scriptScopeKind: 'character',
            scriptOwnerId: 'Alice.png',
            scriptId: 'hud-script',
            extensionId: 'ext.tracker',
        },
        rpcHandler(msg) {
            rpcCalls.push(msg);
            return {};
        },
    });

    // Hydrate via context_sync snapshot containing ALL 6+1 scopes + both own floor (1) and latest floor (3)
    hostPort.postMessage({
        type: 'context_sync',
        revision: 1,
        snapshot: {
            revision: 3,
            chat: [
                { mes: 'm0', swipe_id: 0 },
                { mes: 'm1', swipe_id: 0 },
                { mes: 'm2', swipe_id: 2 },
                { mes: 'm3', swipe_id: 1 },
            ],
            characters: [{ name: 'Alice' }],
            characterId: 0,
            characterStorageId: 'Alice.png',
            name1: 'User',
            name2: 'Alice',
            chatId: 'chat-alpha',
            chatMetadata: {},
            messageId: 1,
            swipeId: 0,
            lastMessageId: 3,
            latestSwipeId: 1,
            globalVariables: { g: 1 },
            presetVariables: { p: 2 },
            characterVariables: { c: 3 },
            variables: { ch: 4 },
            messageVariables: { floor: 1, owner: 'floor-1' },
            latestMessageVariables: { floor: 3, owner: 'latest-floor-3' },
            scriptVariables: { s: 5 },
            extensionVariables: { e: 6 },
        },
    });
    await new Promise((r) => setTimeout(r, 10));

    // Non-last floor (messageId: 1, lastMessageId: 3) MUST return floor 1 synchronously (NOT a Promise, NOT floor 3!)
    const ownMsg = sandbox.getVariables({ type: 'message' });
    assert.equal(typeof ownMsg?.then, 'undefined', 'default message read on hydrated non-last floor must be synchronous');
    assert.deepEqual(plain(ownMsg), { floor: 1, owner: 'floor-1' });

    // Explicit 'latest' or -1 reads floor 3 (latestSwipeId: 1) synchronously
    const latestMsg = sandbox.getVariables({ type: 'message', message_id: 'latest' });
    assert.equal(typeof latestMsg?.then, 'undefined');
    assert.deepEqual(plain(latestMsg), { floor: 3, owner: 'latest-floor-3' });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'message', message_id: -1 })), { floor: 3, owner: 'latest-floor-3' });

    // Every scope present in snapshot is hydrated synchronously with zero RPCs
    assert.deepEqual(plain(sandbox.getVariables({ type: 'global' })), { g: 1 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'preset' })), { p: 2 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'character' })), { c: 3 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { ch: 4 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'script' })), { s: 5 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'extension' })), { e: 6 });
    assert.equal(rpcCalls.length, 0);
});

test('same-floor different-swipe mirror isolation separates swipe_id 0 and swipe_id 1', async () => {
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: {
            chatKey: 'chat-swipes',
            messageId: 1,
            swipeId: 0,
        },
        initialMirror: {
            revision: 1,
            chatKey: 'chat-swipes',
            messageId: 1,
            swipeId: 0,
            lastMessageId: 1,
            latestSwipeId: 0,
            variables: {
                messageById: {
                    '1:0': { route: 'peaceful', hp: 100 },
                    '1:1': { route: 'battle', hp: 40 },
                },
            },
        },
        rpcHandler(msg) {
            return {
                __ttVarResult: true,
                scope: 'message',
                scopeKey: resolveCanonicalScopeKey(
                    { stableChatId: 'chat-swipes', messageId: 1, swipeId: 0 },
                    msg.params.option,
                ),
                revision: 2,
                variables: msg.params.variables,
            };
        },
    });

    assert.deepEqual(plain(sandbox.getVariables({ type: 'message' })), { route: 'peaceful', hp: 100 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'message', swipe_id: 0 })), { route: 'peaceful', hp: 100 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'message', swipe_id: 1 })), { route: 'battle', hp: 40 });

    // Mutating swipe 0 must NOT affect swipe 1
    sandbox.replaceVariables({ route: 'peaceful', hp: 90 }, { type: 'message', swipe_id: 0 });
    await sandbox.flushVariables();
    assert.deepEqual(plain(sandbox.getVariables({ type: 'message', swipe_id: 0 })), { route: 'peaceful', hp: 90 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'message', swipe_id: 1 })), { route: 'battle', hp: 40 });

    // Authoritative mirrorSync for swipe 1 updates ONLY swipe 1 and NEVER overwrites swipe 0
    hostPort.postMessage({
        type: 'mirrorSync',
        scope: 'message',
        scopeKey: 'message:chat-swipes:1:1',
        revision: 3,
        variables: { route: 'boss', hp: 15 },
    });
    await new Promise((r) => setTimeout(r, 10));
    assert.deepEqual(plain(sandbox.getVariables({ type: 'message', swipe_id: 0 })), { route: 'peaceful', hp: 90 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'message', swipe_id: 1 })), { route: 'boss', hp: 15 });
});

test('in-flight write failure after newer authoritative mirrorSync rolls back to newest base revision (x=3, NOT x=1)', async () => {
    /** @type {Array<(err: Error) => void>} */
    const rejectWrite = [];
    const { sandbox, hostPort, hostMessages } = createSandboxVm({
        scopeContext: { chatKey: 'chat-repro' },
        initialMirror: {
            revision: 1,
            chatKey: 'chat-repro',
            variables: { chat: { x: 1 } },
        },
        rpcHandler() {
            return new Promise((_resolve, reject) => {
                rejectWrite.push(reject);
            });
        },
    });

    const rollbackEvents = [];
    sandbox.eventOn('TAVERN_HELPER_WRITE_ROLLBACK', (payload) => rollbackEvents.push(plain(payload)));

    // 1. Base is { x: 1 } rev 1 -> optimistic write sets x = 2 while RPC stays in-flight
    sandbox.insertOrAssignVariables({ x: 2 }, { type: 'chat' });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { x: 2 });
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(rejectWrite.length, 1);

    // 2. While write x=2 is still pending, authoritative mirrorSync rev 5 arrives with { x: 3 }
    hostPort.postMessage({
        type: 'mirrorSync',
        scope: 'chat',
        scopeKey: 'chat:chat-repro',
        revision: 5,
        variables: { x: 3 },
    });
    await new Promise((r) => setTimeout(r, 10));

    // Pending optimistic op x=2 is still replayed on top while in-flight
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { x: 2 });

    // 3. Now write x=2 FAILS -> pending op removed -> mirror MUST become { x: 3 } (NOT { x: 1 }!)
    rejectWrite[0](new Error('conflict on write'));
    await sandbox.flushVariables();

    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { x: 3 });
    assert.equal(rollbackEvents.length, 1);
    assert.equal(rollbackEvents[0].scope, 'chat');
    assert.equal(rollbackEvents[0].scopeKey, 'chat:chat-repro');
    assert.deepEqual(rollbackEvents[0].variables, { x: 3 });
    assert.ok(rollbackEvents[0].error.includes('conflict on write'));
    assert.ok(hostMessages.some((m) => m.type === 'violation' && m.code === 'TAVERN_HELPER_WRITE_ROLLBACK'));
});

test('cross-script mirrorSync isolation prevents Script A payload from mutating Script B and blocks raw VARIABLES_UPDATED overwrites', async () => {
    const { sandbox: scriptB, hostPort: portB } = createSandboxVm({
        scopeContext: {
            chatKey: 'chat-iso',
            scriptScopeKind: 'character',
            scriptOwnerId: 'Hero',
            scriptId: 'B',
        },
        initialMirror: {
            revision: 1,
            chatKey: 'chat-iso',
            scriptMeta: {
                scriptScopeKind: 'character',
                scriptOwnerId: 'Hero',
                scriptId: 'B',
                scriptName: 'Script B',
            },
            variables: {
                chat: { shared: 'v1' },
                script: { B: { owner: 'B', count: 10 } },
            },
        },
    });

    assert.deepEqual(plain(scriptB.getVariables({ type: 'script' })), { owner: 'B', count: 10 });

    // Script A's authoritative mirrorSync MUST NOT overwrite Script B's mirror
    portB.postMessage({
        type: 'mirrorSync',
        scope: 'script',
        scopeKey: 'script:character:Hero:A',
        revision: 9,
        variables: { owner: 'A', hijacked: true },
    });

    // Raw untyped VARIABLES_UPDATED event MUST NOT mutate mirror either
    const receivedEvents = [];
    scriptB.eventOn('VARIABLES_UPDATED', (vars, scope) => receivedEvents.push({ vars: plain(vars), scope }));
    portB.postMessage({
        type: 'event',
        eventType: 'VARIABLES_UPDATED',
        args: [{ shared: 'spoofed-by-raw-event' }, 'chat'],
    });
    await new Promise((r) => setTimeout(r, 15));

    assert.deepEqual(plain(scriptB.getVariables({ type: 'script' })), { owner: 'B', count: 10 });
    assert.deepEqual(plain(scriptB.getVariables({ type: 'chat' })), { shared: 'v1' });
    assert.equal(receivedEvents.length, 1);

    // Script B's OWN matching scopeKey DOES apply cleanly
    portB.postMessage({
        type: 'mirrorSync',
        scope: 'script',
        scopeKey: `script:${encodeScriptInstanceKey('character', 'Hero', 'B')}`,
        revision: 2,
        variables: { owner: 'B', count: 11 },
    });
    await new Promise((r) => setTimeout(r, 10));
    assert.deepEqual(plain(scriptB.getVariables({ type: 'script' })), { owner: 'B', count: 11 });
});

test('honest cold deleteVariable respects deleteOccurred=false and async updateVariablesWith merges concurrent revision updates', async () => {
    const { sandbox: coldSandbox } = createSandboxVm({
        rpcHandler(msg) {
            if (msg.method === 'deleteVariable') {
                return {
                    __ttVarResult: true,
                    scope: 'chat',
                    scopeKey: 'chat:',
                    revision: 2,
                    variables: { keep: 1 },
                    deleteOccurred: false,
                };
            }
            return {};
        },
    });

    const delRes = await coldSandbox.deleteVariable('nonexistent.key', { type: 'chat' });
    assert.equal(delRes.delete_occurred, false);
    assert.deepEqual(plain(delRes.variables), { keep: 1 });

    // Revision-safe async updateVariablesWith: concurrent mirrorSync updates b=99 while updater sets a=2
    let releaseUpdater;
    let updaterRuns = 0;
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'chat-async' },
        initialMirror: {
            revision: 1,
            chatKey: 'chat-async',
            variables: { chat: { a: 1, b: 1 } },
        },
        rpcHandler(msg) {
            return {
                __ttVarResult: true,
                scope: 'chat',
                scopeKey: 'chat:chat-async',
                revision: 3,
                variables: msg.params.variables,
            };
        },
    });

    const updatePromise = sandbox.updateVariablesWith(async (draft) => {
        updaterRuns += 1;
        if (updaterRuns === 1) {
            await new Promise((r) => { releaseUpdater = r; });
        }
        draft.a = 2;
        return draft;
    }, { type: 'chat' });

    await new Promise((r) => setTimeout(r, 5));
    hostPort.postMessage({
        type: 'mirrorSync',
        scope: 'chat',
        scopeKey: 'chat:chat-async',
        revision: 2,
        variables: { a: 1, b: 99 },
    });
    await new Promise((r) => setTimeout(r, 10));
    releaseUpdater();

    const updated = await updatePromise;
    await sandbox.flushVariables();
    assert.equal(updaterRuns, 2, 'async updater must re-apply against newer concurrent revision');
    assert.deepEqual(plain(updated), { a: 2, b: 99 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { a: 2, b: 99 });
});

test('toast sanitization forces escapeHtml=true, strips unsafe fields, bounds strings, and coerces invalid levels to info', async () => {
    const poisoned = {
        level: 'constructor',
        message: '<img src=x onerror=alert(1)>' + 'A'.repeat(2500),
        title: '<b>Title</b>' + 'T'.repeat(300),
        options: {
            escapeHtml: false,
            target: 'body',
            toastClass: 'evil-toast',
            iconClasses: { info: 'evil' },
            onclick: () => {},
            onShown: () => {},
            onHidden: () => {},
            timeOut: -50,
            extendedTimeOut: 999999,
            preventDuplicates: true,
            progressBar: true,
            closeButton: false,
            newestOnTop: true,
            positionClass: 'toast-evil-position',
        },
    };

    const sanitized = sanitizeToastRequest(poisoned);
    assert.equal(sanitized.level, 'info');
    assert.equal(sanitized.message.length, 2000);
    assert.equal(sanitized.title.length, 200);
    assert.deepEqual(sanitized.options, {
        timeOut: 0,
        extendedTimeOut: 60000,
        preventDuplicates: true,
        progressBar: true,
        closeButton: false,
        newestOnTop: true,
        escapeHtml: true,
    });
    assert.equal('target' in sanitized.options, false);
    assert.equal('onclick' in sanitized.options, false);
    assert.equal('positionClass' in sanitized.options, false);

    // Valid allowlisted positionClass is preserved while escapeHtml stays hardcoded true
    const validPos = sanitizeToastRequest({
        level: 'warning',
        message: 'Low HP',
        title: 'Alert',
        options: { positionClass: 'toast-bottom-right', escapeHtml: false },
    });
    assert.equal(validPos.level, 'warning');
    assert.equal(validPos.options.positionClass, 'toast-bottom-right');
    assert.equal(validPos.options.escapeHtml, true);

    // dispatchHostToast never invokes dynamic prototype property on window.toastr
    const prevWindow = globalThis.window;
    const toastrCalls = [];
    globalThis.window = /** @type {any} */ ({
        toastr: {
            info: (m, t, o) => toastrCalls.push({ level: 'info', m, t, o }),
            success: (m, t, o) => toastrCalls.push({ level: 'success', m, t, o }),
            warning: (m, t, o) => toastrCalls.push({ level: 'warning', m, t, o }),
            error: (m, t, o) => toastrCalls.push({ level: 'error', m, t, o }),
            clear: () => toastrCalls.push({ level: 'clear' }),
        },
    });
    try {
        dispatchHostToast({ level: '__proto__', message: '<b>hi</b>', title: 't', options: { escapeHtml: false, target: 'body' } });
        assert.equal(toastrCalls.length, 1);
        assert.equal(toastrCalls[0].level, 'info');
        assert.equal(toastrCalls[0].o.escapeHtml, true);
        assert.equal('target' in toastrCalls[0].o, false);

        // RPC dispatcher toast route applies identical sanitization
        const received = [];
        const dispatch = createSandboxRpcDispatcher({
            bridge: null,
            activeFloorGenerations: new Set(),
            activeAudioClips: new Map(),
            getHostPort: () => null,
            isDisposed: () => false,
            withSuppressedEcho: (fn) => fn(),
            pushContextSnapshot: async () => {},
            onToast: (req) => received.push(req),
        });
        await dispatch('toast', { level: 'constructor', message: 'xss', options: { escapeHtml: false, onclick: () => {} } });
        assert.equal(received.length, 1);
        assert.equal(received[0].level, 'info');
        assert.equal(received[0].options.escapeHtml, true);
        assert.equal('onclick' in received[0].options, false);
    } finally {
        globalThis.window = prevWindow;
    }
});

test('offline YAML roundtrips nested arrays, block scalars, flow structures, and throws on malformed YAML instead of truncating', () => {
    const { sandbox } = createSandboxVm();
    const { YAML } = sandbox;

    // Nested matrix roundtrip (exact P2-01 requirement)
    const nestedInput = { matrix: [[1, 2], [3, 4]], hp: 12 };
    const serialized = YAML.stringify(nestedInput);
    assert.deepEqual(plain(YAML.parse(serialized)), nestedInput);

    // Deep 3D array, array of objects, Unicode keys, and QUOTE_DOUBLE roundtrip
    const complex = {
        cube: [[[1, 2], [3]], [[4, 5]]],
        party: [
            { name: 'Hero', skills: ['Slash', 'Guard'], stats: { hp: 100, mp: 30 } },
            { name: 'Mage', skills: [], stats: { hp: 60, mp: 120 } },
        ],
        体力: '80/100',
        active: true,
        empty: null,
    };
    const complexYaml = YAML.stringify(complex, { defaultStringType: 'QUOTE_DOUBLE' });
    assert.deepEqual(plain(YAML.parse(complexYaml)), complex);

    // Flow sequences, flow maps, quoted strings with escapes, inline comments, and block scalars
    const handWritten = [
        '---',
        'flow_arr: [1, [2, 3], { a: "x: y", b: \'it\'\'s\' }] # trailing comment',
        'literal: |-',
        '  line 1',
        '  line 2',
        'folded: >-',
        '  hello',
        '  world',
        'hp: 12',
    ].join('\n');
    assert.deepEqual(plain(YAML.parse(handWritten)), {
        flow_arr: [1, [2, 3], { a: 'x: y', b: "it's" }],
        literal: 'line 1\nline 2',
        folded: 'hello world',
        hp: 12,
    });

    // Malformed YAML MUST throw instead of silently dropping trailing keys or returning partial parses
    assert.throws(() => YAML.parse('a: 1\n  b: 2'), /indentation|Malformed/i);
    assert.throws(() => YAML.parse('a: 1\nstray_token_without_colon'), /expected mapping key|Malformed/i);
    assert.throws(() => YAML.parse('items:\n  - 1\n   bad_indent: 2'), /indentation|Malformed/i);
    assert.throws(() => YAML.parse('flow: [1, 2\nb: 3'), /unclosed flow/i);
    assert.throws(() => YAML.parse('bad: "unterminated'), /unterminated/i);
    assert.throws(() => YAML.parse('a: 1\n\tb: 2'), /tabs/i);
});

test('unsupported overlay slot rejects explicitly without mutating dataset, and live getContext + script APIs enforce strict contracts', async () => {
    const fakeContainer = /** @type {any} */ ({ dataset: {} });
    let liveCtx = { presetName: 'Preset1', characterName: 'Alice', scriptScopeKind: 'global', scriptOwnerId: '' };
    const observedContexts = [];

    const mockBridge = /** @type {any} */ ({
        getVariables: async (ctx) => {
            observedContexts.push(ctx);
            return { scope: 'chat', variables: { ok: true }, revision: 1 };
        },
    });

    const dispatchNoOverlay = createSandboxRpcDispatcher({
        container: fakeContainer,
        getContext: () => liveCtx,
        bridge: mockBridge,
        activeFloorGenerations: new Set(),
        activeAudioClips: new Map(),
        getHostPort: () => null,
        isDisposed: () => false,
        withSuppressedEcho: (fn) => fn(),
        pushContextSnapshot: async () => {},
    });

    // Unsupported overlay slot MUST reject explicitly and NEVER touch dataset.ttOverlayMode
    await assert.rejects(
        () => dispatchNoOverlay('requestOverlaySlot', { options: { mode: 'floating' } }),
        /Overlay slot is not supported by this host container/,
    );
    await assert.rejects(
        () => dispatchNoOverlay('closeOverlaySlot', {}),
        /Overlay slot is not supported by this host container/,
    );
    assert.equal(fakeContainer.dataset.ttOverlayMode, undefined);

    // Unsupported getScriptTrees / replaceScriptTrees MUST throw instead of returning fake []
    await assert.rejects(
        () => dispatchNoOverlay('getScriptTrees', {}),
        /getScriptTrees is not supported/,
    );
    await assert.rejects(
        () => dispatchNoOverlay('replaceScriptTrees', { trees: [] }),
        /replaceScriptTrees is not supported/,
    );

    // Live getContext reflects updated context on subsequent RPCs
    await dispatchNoOverlay('getVariables', { option: { scope: 'chat' } });
    liveCtx = { presetName: 'Preset2', characterName: 'Bob', scriptScopeKind: 'global', scriptOwnerId: '' };
    await dispatchNoOverlay('getVariables', { option: { scope: 'chat' } });
    assert.deepEqual(observedContexts.map((c) => c.characterName), ['Alice', 'Bob']);

    // Host overlay callbacks work when explicitly provided
    const overlayCalls = [];
    const dispatchWithOverlay = createSandboxRpcDispatcher({
        container: fakeContainer,
        getContext: () => liveCtx,
        bridge: mockBridge,
        activeFloorGenerations: new Set(),
        activeAudioClips: new Map(),
        getHostPort: () => null,
        isDisposed: () => false,
        withSuppressedEcho: (fn) => fn(),
        pushContextSnapshot: async () => {},
        onOverlayRequest: (req) => { overlayCalls.push(['open', req]); },
        onOverlayClose: () => { overlayCalls.push(['close']); },
    });
    assert.deepEqual(await dispatchWithOverlay('requestOverlaySlot', { options: { mode: 'sidebar', title: 'HUD' } }), { ok: true, mode: 'sidebar' });
    assert.deepEqual(await dispatchWithOverlay('closeOverlaySlot', {}), { ok: true, mode: 'closed' });
    assert.equal(fakeContainer.dataset.ttOverlayMode, undefined);
    assert.deepEqual(overlayCalls, [['open', { mode: 'sidebar', title: 'HUD' }], ['close']]);
});

test('installTavernHelperApi exposes dedicated onMirrorSync channel and composite script + preset export commands', async () => {
    const invoked = [];
    const api = /** @type {any} */ ({});
    installTavernHelperApi(api, {
        safeInvoke: async (cmd, args) => {
            invoked.push({ cmd, request: args.request });
            const action = args.request.action;
            if (action === 'replace_variables') {
                return { scope: 'script', variables: args.request.variables, revision: 7 };
            }
            if (action === 'list_scope_scripts') return [{ id: 's1' }];
            if (action === 'replace_scope_scripts') return args.request.scripts;
            if (action === 'sanitize_preset_for_export') return { sanitized: true, preset: args.request.preset };
            return { ok: true };
        },
    });

    const mirrorSyncs = [];
    const varEvents = [];
    api.tavernHelper.onMirrorSync((p) => mirrorSyncs.push(p));
    api.tavernHelper.subscribeEvents('VARIABLES_UPDATED', (e) => varEvents.push(e));

    await api.tavernHelper.replaceVariables(
        { scriptScopeKind: 'character', scriptOwnerId: 'Hero', scriptId: 'A' },
        { score: 42 },
        { scope: 'script' },
    );

    assert.equal(mirrorSyncs.length, 1);
    assert.equal(mirrorSyncs[0].scopeKey, `script:${encodeScriptInstanceKey('character', 'Hero', 'A')}`);
    assert.equal(mirrorSyncs[0].revision, 7);
    assert.deepEqual(mirrorSyncs[0].variables, { score: 42 });
    assert.equal(varEvents.length, 1);
    assert.deepEqual(varEvents[0].args[2], { scopeKey: `script:${encodeScriptInstanceKey('character', 'Hero', 'A')}`, revision: 7 });

    // Composite script commands + getScriptTrees / replaceScriptTrees / sanitizePresetForExport
    await api.tavernHelper.deleteScript({ scope: 'character', ownerId: 'Hero', id: 'A' });
    await api.tavernHelper.deleteScript('preset', 'P1', 'B');
    await api.tavernHelper.approveScript({ scope: 'character', ownerId: 'Hero', id: 'A', expectedSha256: 'deadbeef' });
    await api.tavernHelper.revokeScriptApproval({ scope: 'character', ownerId: 'Hero', id: 'A' });
    await api.tavernHelper.updateScriptButtons({ scope: 'character', ownerId: 'Hero', id: 'A', buttons: [{ name: 'Run', visible: true }] });
    await api.tavernHelper.getScriptTrees({ scope: 'preset', ownerId: 'P1' });
    await api.tavernHelper.replaceScriptTrees({ scope: 'preset', ownerId: 'P1', scripts: [{ id: 's2' }] });
    await api.tavernHelper.sanitizePresetForExport('P1', { prompt: 'hi' });

    const expectedDefaultLocale = String(globalThis.navigator?.language || '').trim().toLowerCase();
    const scriptRequests = invoked.slice(1).map((i) => i.request);
    assert.deepEqual(scriptRequests, [
        { action: 'delete_script', scope: 'character', ownerId: 'Hero', id: 'A' },
        { action: 'delete_script', scope: 'preset', ownerId: 'P1', id: 'B' },
        { action: 'approve_script', scope: 'character', ownerId: 'Hero', id: 'A', expectedSha256: 'deadbeef', locale: expectedDefaultLocale },
        { action: 'revoke_script_approval', scope: 'character', ownerId: 'Hero', id: 'A' },
        { action: 'update_script_buttons', scope: 'character', ownerId: 'Hero', id: 'A', buttons: [{ name: 'Run', visible: true }] },
        { action: 'list_scope_scripts', scope: 'preset', ownerId: 'P1' },
        { action: 'replace_scope_scripts', scope: 'preset', ownerId: 'P1', scripts: [{ id: 's2' }] },
        { action: 'sanitize_preset_for_export', presetName: 'P1', preset: { prompt: 'hi' } },
    ]);

    // approveScript forwards active UI locale (getCurrentLocale -> document.lang -> navigator.language -> '')
    const prevSillyTavern = globalThis.SillyTavern;
    const prevNavigatorDesc = Object.getOwnPropertyDescriptor(globalThis, 'navigator');
    try {
        globalThis.SillyTavern = { getContext: () => ({ getCurrentLocale: () => 'zh-CN' }) };
        await api.tavernHelper.approveScript({ scope: 'global', id: 'L1', expectedSha256: 'a1' });
        assert.equal(invoked.at(-1).request.locale, 'zh-cn');

        await api.tavernHelper.approveScript({ scope: 'global', id: 'L2', expectedSha256: 'a2', locale: 'zh-TW' });
        assert.equal(invoked.at(-1).request.locale, 'zh-TW');

        delete globalThis.SillyTavern;
        Object.defineProperty(globalThis, 'navigator', { value: {}, configurable: true, writable: true });
        await api.tavernHelper.approveScript({ scope: 'global', id: 'L3', expectedSha256: 'a3' });
        assert.equal(invoked.at(-1).request.locale, '');
    } finally {
        if (prevSillyTavern === undefined) delete globalThis.SillyTavern;
        else globalThis.SillyTavern = prevSillyTavern;
        if (prevNavigatorDesc) Object.defineProperty(globalThis, 'navigator', prevNavigatorDesc);
    }
});

test('P0-R2-02: replaceScriptTrees rejects invalid payloads, enforces sandbox ownership, and emits onScriptScopeChanged', async () => {
    const replacedCalls = [];
    const mockBridge = /** @type {any} */ ({
        listScopeScripts: async (scope, ownerId) => [{ scope, ownerId, id: 'existing' }],
        replaceScopeScripts: async (scope, ownerId, scripts) => {
            replacedCalls.push({ scope, ownerId, scripts });
            return scripts;
        },
    });

    // Floor sandbox for character Alice_2
    const floorDispatch = createSandboxRpcDispatcher({
        getContext: () => ({ characterId: 'Alice_2', characterName: 'Alice', presetName: 'MainPreset' }),
        bridge: mockBridge,
        activeFloorGenerations: new Set(),
        activeAudioClips: new Map(),
        getHostPort: () => null,
        isDisposed: () => false,
        withSuppressedEcho: (fn) => fn(),
        pushContextSnapshot: async () => {},
    });

    // Invalid non-array / non-object trees MUST throw and NEVER coerce to []
    for (const badTrees of [null, undefined, 'bad', 42, { id: 'x' }, [null], ['str'], [[]]]) {
        await assert.rejects(
            () => floorDispatch('replaceScriptTrees', { trees: badTrees }),
            /replaceScriptTrees requires an array of script tree nodes/,
        );
    }
    assert.equal(replacedCalls.length, 0, 'invalid payload must never invoke replaceScopeScripts');

    // Floor sandbox cannot target global, preset, or another character
    await assert.rejects(() => floorDispatch('replaceScriptTrees', { trees: [{ id: 's1' }], option: { scope: 'global' } }), /not authorized/i);
    await assert.rejects(() => floorDispatch('getScriptTrees', { option: { scope: 'preset', ownerId: 'MainPreset' } }), /not authorized/i);
    await assert.rejects(() => floorDispatch('replaceScriptTrees', { trees: [{ id: 's1' }], option: { scope: 'character', ownerId: 'Bob' } }), /not authorized/i);

    // Floor sandbox CAN manage its own active character scope
    await floorDispatch('replaceScriptTrees', { trees: [{ id: 's1' }] });
    assert.deepEqual(replacedCalls, [{ scope: 'character', ownerId: 'Alice_2', scripts: [{ id: 's1' }] }]);

    // Floor sandbox with NO active character MUST reject
    const noCharDispatch = createSandboxRpcDispatcher({
        getContext: () => ({ presetName: 'MainPreset' }),
        bridge: mockBridge,
        activeFloorGenerations: new Set(),
        activeAudioClips: new Map(),
        getHostPort: () => null,
        isDisposed: () => false,
        withSuppressedEcho: (fn) => fn(),
        pushContextSnapshot: async () => {},
    });
    await assert.rejects(() => noCharDispatch('getScriptTrees', {}), /not authorized/i);

    // Mounted preset background script can ONLY manage its own (preset, P1) unless allowScriptManagementScopes permits
    const bgDispatch = createSandboxRpcDispatcher({
        getContext: () => ({ scriptScopeKind: 'preset', scriptOwnerId: 'P1', characterId: 'Alice_2' }),
        bridge: mockBridge,
        activeFloorGenerations: new Set(),
        activeAudioClips: new Map(),
        getHostPort: () => null,
        isDisposed: () => false,
        withSuppressedEcho: (fn) => fn(),
        pushContextSnapshot: async () => {},
    });
    await assert.rejects(() => bgDispatch('replaceScriptTrees', { trees: [{ id: 'g1' }], option: { scope: 'global' } }), /not authorized/i);
    await assert.rejects(() => bgDispatch('replaceScriptTrees', { trees: [{ id: 'c1' }], option: { scope: 'character', ownerId: 'Alice_2' } }), /not authorized/i);
    await assert.rejects(() => bgDispatch('replaceScriptTrees', { trees: [{ id: 'p2' }], option: { scope: 'preset', ownerId: 'P2' } }), /not authorized/i);
    await bgDispatch('replaceScriptTrees', { trees: [{ id: 'p1' }] });
    assert.deepEqual(replacedCalls[1], { scope: 'preset', ownerId: 'P1', scripts: [{ id: 'p1' }] });

    // Explicit allowScriptManagementScopes authorizes cross-scope management
    const allowedDispatch = createSandboxRpcDispatcher({
        getContext: () => ({ scriptScopeKind: 'preset', scriptOwnerId: 'P1' }),
        bridge: mockBridge,
        allowScriptManagementScopes: ['global'],
        activeFloorGenerations: new Set(),
        activeAudioClips: new Map(),
        getHostPort: () => null,
        isDisposed: () => false,
        withSuppressedEcho: (fn) => fn(),
        pushContextSnapshot: async () => {},
    });
    await allowedDispatch('replaceScriptTrees', { trees: [{ id: 'g-ok' }], option: { scope: 'global' } });
    assert.deepEqual(replacedCalls[2], { scope: 'global', ownerId: '', scripts: [{ id: 'g-ok' }] });

    // API layer validates non-array scripts and emits onScriptScopeChanged across all script mutations
    const scopeEvents = [];
    const api = /** @type {any} */ ({});
    installTavernHelperApi(api, {
        safeInvoke: async (_cmd, args) => {
            if (args.request.action === 'upsert_script') return args.request.script;
            if (args.request.action === 'replace_scope_scripts') return args.request.scripts;
            return { ok: true };
        },
    });
    api.tavernHelper.onScriptScopeChanged((evt) => scopeEvents.push(evt));

    await assert.rejects(
        () => api.tavernHelper.replaceScriptTrees({ scope: 'character', ownerId: 'Alice', scripts: null }),
        /replaceScriptTrees requires an array of script tree nodes/,
    );
    await assert.rejects(
        () => api.tavernHelper.replaceScopeScripts('character', 'Alice', 'not-an-array'),
        /requires an array of script tree nodes/,
    );
    assert.equal(scopeEvents.length, 0);

    await api.tavernHelper.upsertScript({ id: 'u1', scopeKind: 'character', ownerId: 'Alice' });
    await api.tavernHelper.replaceScopeScripts('preset', 'P1', [{ id: 's1' }]);
    await api.tavernHelper.replaceScriptTrees({ scope: 'global', scripts: [{ id: 'g1' }] });
    await api.tavernHelper.deleteScript({ scope: 'character', ownerId: 'Alice', id: 'u1' });
    await api.tavernHelper.approveScript({ scope: 'preset', ownerId: 'P1', id: 's1', expectedSha256: 'abc' });
    await api.tavernHelper.revokeScriptApproval({ scope: 'preset', ownerId: 'P1', id: 's1' });
    assert.deepEqual(scopeEvents, [
        { scope: 'character', ownerId: 'Alice' },
        { scope: 'preset', ownerId: 'P1' },
        { scope: 'global', ownerId: '' },
        { scope: 'character', ownerId: 'Alice' },
        { scope: 'preset', ownerId: 'P1' },
        { scope: 'preset', ownerId: 'P1' },
    ]);
});

test('P1-R2-05: historical floor 0 chat mirror is isolated from live floor 2 chat writes', async () => {
    assert.equal(
        resolveCanonicalScopeKey({ stableChatId: 'chat-hist', messageId: 0, swipeId: 0, lastMessageId: 2 }, { scope: 'chat' }),
        'chat:chat-hist:floor:0:0',
    );
    assert.equal(
        resolveCanonicalScopeKey({ stableChatId: 'chat-hist', messageId: 2, swipeId: 0, lastMessageId: 2 }, { scope: 'chat' }),
        'chat:chat-hist',
    );
    assert.equal(
        resolveCanonicalScopeKey({ stableChatId: 'chat-hist', messageId: 2, swipeId: 0, lastMessageId: 2 }, { scope: 'chat', message_id: 0 }),
        'chat:chat-hist:floor:0:0',
    );

    const ports = [];
    const broadcast = (payload) => { for (const p of ports) p.postMessage({ type: 'mirrorSync', ...payload }); };
    const sharedRpc = (msg) => {
        if (msg.method === 'replaceVariables') {
            const payload = { scope: 'chat', scopeKey: 'chat:chat-hist', revision: 2, variables: msg.params.variables };
            broadcast(payload);
            return { __ttVarResult: true, ...payload };
        }
        return {};
    };

    const floor0 = createSandboxVm({
        scopeContext: { chatKey: 'chat-hist', messageId: 0, swipeId: 0, lastMessageId: 2 },
        initialMirror: {
            revision: 1,
            chatKey: 'chat-hist',
            messageId: 0,
            swipeId: 0,
            lastMessageId: 2,
            variables: { chat: { hp: 100, chapter: 1 } },
        },
        rpcHandler: sharedRpc,
    });
    const floor2 = createSandboxVm({
        scopeContext: { chatKey: 'chat-hist', messageId: 2, swipeId: 0, lastMessageId: 2 },
        initialMirror: {
            revision: 1,
            chatKey: 'chat-hist',
            messageId: 2,
            swipeId: 0,
            lastMessageId: 2,
            variables: { chat: { hp: 50, chapter: 3 } },
        },
        rpcHandler: sharedRpc,
    });
    ports.push(floor0.hostPort, floor2.hostPort);

    floor2.sandbox.replaceVariables({ hp: 10, chapter: 3 }, { type: 'chat' });
    await floor2.sandbox.flushVariables();
    await new Promise((r) => setTimeout(r, 15));

    assert.deepEqual(plain(floor2.sandbox.getVariables({ type: 'chat' })), { hp: 10, chapter: 3 });
    assert.deepEqual(plain(floor0.sandbox.getVariables({ type: 'chat' })), { hp: 100, chapter: 1 }, 'floor 0 historical mirror must NOT be clobbered by live tail chat write');
    assert.deepEqual(jsonPlain(floor0.sandbox.SillyTavern.getContext().variables), { hp: 100, chapter: 1 });
    assert.deepEqual(plain(floor0.sandbox.getVariables({ type: 'chat', message_id: 'latest' })), { hp: 10, chapter: 3 });
});

test('P1-R2-06: dual-sandbox concurrent updateVariablesWith converges via server-side expectedRevision CAS retry', async () => {
    let serverState = { a: 0, b: 0 };
    let serverRev = 1;
    const ports = [];
    const seenExpectedRevisions = [];

    const casRpcHandler = (msg) => {
        if (msg.method === 'getVariables') {
            return {
                __ttVarResult: true,
                scope: 'chat',
                scopeKey: 'chat:cas-room',
                revision: serverRev,
                variables: structuredClone(serverState),
            };
        }
        if (msg.method === 'replaceVariables') {
            const expected = msg.params.option?.expectedRevision;
            seenExpectedRevisions.push(expected);
            if (typeof expected === 'number' && expected !== serverRev) {
                const err = new Error(`Conflict: revision mismatch (expected ${expected}, actual ${serverRev})`);
                /** @type {any} */ (err).code = 'CONFLICT';
                throw err;
            }
            serverState = structuredClone(msg.params.variables);
            serverRev += 1;
            const committed = {
                scope: 'chat',
                scopeKey: 'chat:cas-room',
                revision: serverRev,
                variables: structuredClone(serverState),
            };
            for (const p of ports) p.postMessage({ type: 'mirrorSync', ...committed });
            return { __ttVarResult: true, ...committed };
        }
        return {};
    };

    const sbA = createSandboxVm({
        scopeContext: { chatKey: 'cas-room' },
        initialMirror: { revision: 1, chatKey: 'cas-room', variables: { chat: { a: 0, b: 0 } } },
        rpcHandler: casRpcHandler,
    });
    const sbB = createSandboxVm({
        scopeContext: { chatKey: 'cas-room' },
        initialMirror: { revision: 1, chatKey: 'cas-room', variables: { chat: { a: 0, b: 0 } } },
        rpcHandler: casRpcHandler,
    });
    ports.push(sbA.hostPort, sbB.hostPort);

    // Concurrent synchronous updateVariablesWith from both sandboxes at revision 1
    sbA.sandbox.updateVariablesWith((d) => { d.a = 1; return d; }, { type: 'chat' });
    sbB.sandbox.updateVariablesWith((d) => { d.b = 1; return d; }, { type: 'chat' });

    await Promise.all([sbA.sandbox.flushVariables(), sbB.sandbox.flushVariables()]);
    await new Promise((r) => setTimeout(r, 15));

    assert.deepEqual(serverState, { a: 1, b: 1 }, 'server state must preserve both concurrent updates');
    assert.equal(serverRev, 3);
    assert.deepEqual(plain(sbA.sandbox.getVariables({ type: 'chat' })), { a: 1, b: 1 });
    assert.deepEqual(plain(sbB.sandbox.getVariables({ type: 'chat' })), { a: 1, b: 1 });
    assert.ok(seenExpectedRevisions.includes(1) && seenExpectedRevisions.includes(2));

    // Also verify async & unhydrated concurrent updateVariablesWith CAS retry
    const sbCold = createSandboxVm({
        scopeContext: { chatKey: 'cas-room' },
        rpcHandler: casRpcHandler,
    });
    ports.push(sbCold.hostPort);
    let releaseCold;
    const coldPromise = sbCold.sandbox.updateVariablesWith(async (d) => {
        if (!releaseCold) await new Promise((r) => { releaseCold = r; });
        d.c = 3;
        return d;
    }, { type: 'chat' });
    await new Promise((r) => setTimeout(r, 10));
    sbA.sandbox.updateVariablesWith((d) => { d.d = 4; return d; }, { type: 'chat' });
    await sbA.sandbox.flushVariables();
    releaseCold();
    const coldRes = await coldPromise;
    assert.deepEqual(plain(coldRes), { a: 1, b: 1, c: 3, d: 4 });
    assert.deepEqual(serverState, { a: 1, b: 1, c: 3, d: 4 });

    // Verify expectedRevision forwarding through API and RPC dispatcher
    const invokedOpts = [];
    const api = /** @type {any} */ ({});
    installTavernHelperApi(api, {
        safeInvoke: async (_cmd, args) => {
            invokedOpts.push(args.request.option);
            return { scope: 'chat', scopeKey: 'chat:cas-room', revision: 4, variables: args.request.variables };
        },
    });
    await api.tavernHelper.replaceVariables({ stableChatId: 'cas-room' }, { a: 2 }, { scope: 'chat', expectedRevision: 3 });
    assert.equal(invokedOpts[0].expectedRevision, 3);
});

test('P1-R2-07: late equal-revision snapshot does not roll back newer confirmed state and host syncMirror separates transportSeq from dataRevision', async () => {
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'chat-rev' },
        initialMirror: { revision: 1, chatKey: 'chat-rev', variables: { chat: { n: 0 } } },
    });

    // Direct authoritative confirmation advances chat mirror to rev=2, { n: 2 }
    hostPort.postMessage({
        type: 'mirrorSync',
        scope: 'chat',
        scopeKey: 'chat:chat-rev',
        revision: 2,
        variables: { n: 2 },
    });
    await new Promise((r) => setTimeout(r, 10));
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { n: 2 });

    // Late full context_sync snapshot at rev=2 with stale { n: 1 } MUST NOT overwrite { n: 2 }
    hostPort.postMessage({
        type: 'context_sync',
        transportSeq: 1,
        snapshot: { revision: 2, chatId: 'chat-rev', variables: { n: 1 } },
    });
    // Late mirror_sync snapshot at dataRevision=2 with stale { n: 1 } MUST NOT overwrite { n: 2 }
    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 1,
        dataRevision: 2,
        mirror: { variables: { chat: { n: 1 } } },
    });
    await new Promise((r) => setTimeout(r, 10));

    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { n: 2 });
    assert.deepEqual(jsonPlain(sandbox.SillyTavern.getContext().variables), { n: 2 });

    // Strictly newer snapshot (rev=3) DOES apply cleanly
    hostPort.postMessage({
        type: 'context_sync',
        transportSeq: 2,
        snapshot: { revision: 3, chatId: 'chat-rev', variables: { n: 3 } },
    });
    await new Promise((r) => setTimeout(r, 10));
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { n: 3 });
    assert.deepEqual(jsonPlain(sandbox.SillyTavern.getContext().variables), { n: 3 });

    // Verify sandbox-host-controller keeps transportSeq strictly separate from authoritative dataRevision
    await withMockDomHost(async ({ container, postedToSandbox, completeHandshake }) => {
        const handle = mountTavernHelperSandbox({
            container,
            html: '<div></div>',
            context: { stableChatId: 'chat-a', characterId: 'Alice', presetName: 'P1' },
            bridge: null,
            headless: true,
        });
        completeHandshake(handle.iframe);
        handle.syncMirror({ scriptMeta: { buttons: [] } });
        handle.syncMirror({ revision: 9, variables: { chat: { k: 1 } } }, { reset: true });
        handle.updateContext({ stableChatId: 'chat-b' });
        handle.dispose();

        const mirrorMsgs = postedToSandbox.filter((m) => m.type === 'mirror_sync');
        assert.equal(mirrorMsgs.length, 2);
        assert.equal(mirrorMsgs[0].transportSeq, 1);
        assert.equal('revision' in mirrorMsgs[0], false, 'syncMirror must never fabricate data revision from host counter');
        assert.equal('dataRevision' in mirrorMsgs[0], false);
        assert.equal(mirrorMsgs[1].transportSeq, 2);
        assert.equal(mirrorMsgs[1].dataRevision, 9);
        assert.equal(mirrorMsgs[1].reset, true);
        const identityMsg = postedToSandbox.find((m) => m.type === 'context_identity_sync');
        assert.ok(identityMsg && identityMsg.replace === true);
        assert.equal(identityMsg.scopeContext.chatKey, 'chat-b');
        assert.equal('characterId' in identityMsg.scopeContext, false);
        assert.equal('presetName' in identityMsg.scopeContext, false);
    });
});

test('P1-R2-08: applyOutputSideEffects broadcasts every committedScopes entry and never emits empty chat:', async () => {
    const mirrorEvents = [];
    const api = /** @type {any} */ ({});
    let nextResponse;
    installTavernHelperApi(api, {
        safeInvoke: async () => nextResponse,
    });
    api.tavernHelper.onMirrorSync((p) => mirrorEvents.push(p));

    // Authoritative committedScopes across chat, message, global, character, preset
    nextResponse = {
        applied: true,
        committedScopes: [
            { scope: 'chat', scopeKey: 'chat:c-9', revision: 4, variables: { gold: 50 } },
            { scope: 'message', scopeKey: 'message:c-9:1:0', revision: 4, variables: { mood: 'brave' }, resolvedMessageId: 1, resolvedSwipeId: 0 },
            { scope: 'global', scopeKey: 'global', revision: 2, variables: { theme: 'dark' } },
            { scope: 'character', scopeKey: 'Alice_2', revision: 3, variables: { affinity: 8 } },
            { scope: 'preset', scopeKey: 'preset:RPG', revision: 5, variables: { diff: 'hard' } },
        ],
    };
    await api.promptTemplate.applyOutputSideEffects({ stableChatId: 'c-9', messageIndex: 1, swipeId: 0, content: 'hi' });
    assert.deepEqual(
        mirrorEvents.map((e) => [e.scope, e.scopeKey, e.revision]),
        [
            ['chat', 'chat:c-9', 4],
            ['message', 'message:c-9:1:0', 4],
            ['global', 'global', 2],
            ['character', 'Alice_2', 3],
            ['preset', 'preset:RPG', 5],
        ],
    );

    // Fallback without committedScopes and without any chat key MUST NOT emit empty 'chat:'
    mirrorEvents.length = 0;
    nextResponse = { applied: true, nextVariables: { orphan: 1 } };
    await api.promptTemplate.applyOutputSideEffects({ messageIndex: 0, swipeId: 0, content: 'hi' });
    assert.equal(mirrorEvents.length, 0, 'must never emit empty scopeKey "chat:"');
});

test('P1-R2-09: camelCase swipeId resolves synchronously on repeat reads and out-of-bounds negative message_id throws', async () => {
    let rpcCount = 0;
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'chat-camel', messageId: 2, swipeId: 0, lastMessageId: 2 },
        rpcHandler(msg) {
            rpcCount += 1;
            if (msg.method === 'getVariables') {
                return {
                    __ttVarResult: true,
                    scope: 'message',
                    scopeKey: 'message:chat-camel:1:2',
                    revision: 4,
                    variables: { branch: 'swipe-2' },
                    resolvedMessageId: 1,
                    resolvedSwipeId: 2,
                };
            }
            return {};
        },
    });

    hostPort.postMessage({
        type: 'context_sync',
        transportSeq: 1,
        snapshot: {
            revision: 1,
            chatId: 'chat-camel',
            messageId: 2,
            swipeId: 0,
            lastMessageId: 2,
            latestSwipeId: 0,
            chat: [
                { mes: 'm0', swipeId: 0 },
                { mes: 'm1', swipeId: 2 },
                { mes: 'm2', swipeId: 0 },
            ],
        },
    });
    await new Promise((r) => setTimeout(r, 10));

    // First read of non-current floor 1 (with camelCase swipeId: 2) fetches via RPC and hydrates message:chat-camel:1:2
    const first = await sandbox.getVariables({ type: 'message', message_id: 1 });
    assert.deepEqual(plain(first), { branch: 'swipe-2' });
    assert.equal(rpcCount, 1);

    // Repeat read MUST resolve synchronously from mirror with zero extra RPCs
    const second = sandbox.getVariables({ type: 'message', message_id: 1 });
    assert.equal(typeof second?.then, 'undefined', 'repeat read on camelCase swipeId floor must be synchronous');
    assert.deepEqual(plain(second), { branch: 'swipe-2' });
    assert.equal(rpcCount, 1);

    // Out-of-bounds negative index (-4 on 3 messages) MUST throw instead of clamping to floor 0
    assert.throws(
        () => sandbox.getVariables({ type: 'message', message_id: -4 }),
        /Message index out of bounds/i,
    );
    assert.throws(
        () => resolveCanonicalScopeKey({ stableChatId: 'chat-camel', lastMessageId: 2 }, { scope: 'message', message_id: -4 }),
        /Message index out of bounds/i,
    );
});

test('P1-R2-11: rebindCharWorldbooks, getCharLorebooks, getCharacter, and replaceCharacter prefer stable characterId', async () => {
    const calls = [];
    const dispatch = createSandboxRpcDispatcher({
        getContext: () => ({ characterId: 'Alice_2', characterName: 'Alice' }),
        bridge: /** @type {any} */ ({
            getCharLorebooks: async (name) => { calls.push(['getCharLorebooks', name]); return { primary: 'B', additional: [] }; },
            rebindCharWorldbooks: async (name, primary, additional) => { calls.push(['rebindCharWorldbooks', name, primary, additional]); return { primary, additional }; },
            getCurrentCharPrimaryLorebook: async (name) => { calls.push(['getCurrentCharPrimaryLorebook', name]); return 'B'; },
            getCharacter: async (_ctx, name) => { calls.push(['getCharacter', name]); return { name }; },
            replaceCharacter: async (_ctx, _char, name) => { calls.push(['replaceCharacter', name]); return { name }; },
        }),
        activeFloorGenerations: new Set(),
        activeAudioClips: new Map(),
        getHostPort: () => null,
        isDisposed: () => false,
        withSuppressedEcho: (fn) => fn(),
        pushContextSnapshot: async () => {},
    });

    await dispatch('rebindCharWorldbooks', { characterName: 'current', primary: 'MainBook', additional: ['Sub'] });
    await dispatch('getCharLorebooks', { options: { name: 'current' } });
    await dispatch('getCurrentCharPrimaryLorebook', {});
    await dispatch('getCharacter', { characterName: 'current' });
    await dispatch('replaceCharacter', { character: { desc: 'x' }, characterName: 'current' });

    assert.deepEqual(calls, [
        ['rebindCharWorldbooks', 'Alice_2', 'MainBook', ['Sub']],
        ['getCharLorebooks', 'Alice_2'],
        ['getCurrentCharPrimaryLorebook', 'Alice_2'],
        ['getCharacter', 'Alice_2'],
        ['replaceCharacter', 'Alice_2'],
    ]);
});

test('P2-R2-01 & P2-R2-02: offline YAML rejects duplicate keys with line numbers and encodeScriptInstanceKey avoids colon collisions', () => {
    const { sandbox } = createSandboxVm();
    const { YAML } = sandbox;

    // Duplicate keys in block mappings (plain, quoted, inline sequence item)
    assert.throws(() => YAML.parse('a: 1\na: 2'), /Duplicate YAML mapping key "a" at line 2/);
    assert.throws(() => YAML.parse('"a": 1\na: 2'), /Duplicate YAML mapping key "a" at line 2/);
    assert.throws(() => YAML.parse('- x: 1\n  x: 2'), /Duplicate YAML mapping key "x" at line 2/);

    // Duplicate keys in flow mappings (single-line and multi-line)
    assert.throws(() => YAML.parse('{ a: 1, a: 2 }'), /Duplicate YAML mapping key "a" at line 1/);
    assert.throws(() => YAML.parse('obj: {\n  k: 1,\n  k: 2\n}'), /Duplicate YAML mapping key "k" at line 3/);

    // Same key in distinct nested objects remains valid
    assert.deepEqual(plain(YAML.parse('x:\n  a: 1\ny:\n  a: 2\ntoString: ok')), { x: { a: 1 }, y: { a: 2 }, toString: 'ok' });

    // Unambiguous composite script instance key prevents colon collisions
    assert.notEqual(
        encodeScriptInstanceKey('preset', 'A:B', 'C'),
        encodeScriptInstanceKey('preset', 'A', 'B:C'),
    );
    assert.notEqual(
        resolveCanonicalScopeKey({ scriptScopeKind: 'preset', scriptOwnerId: 'A:B', scriptId: 'C' }, { scope: 'script' }),
        resolveCanonicalScopeKey({ scriptScopeKind: 'preset', scriptOwnerId: 'A', scriptId: 'B:C' }, { scope: 'script' }),
    );
});

test('P1-R3-05: unified CAS error-settlement rolls back pendingOps on getVariables failure, updater throw, and exhausted retries', async () => {
    // 1. Conflict followed by getVariables failure must NOT leave a ghost optimistic op stuck in pendingOps
    const rollbacksA = [];
    const { sandbox: sbA, hostPort: portA } = createSandboxVm({
        scopeContext: { chatKey: 'chat-cas-a' },
        initialMirror: { revision: 1, chatKey: 'chat-cas-a', variables: { chat: { n: 10 } } },
        rpcHandler(msg) {
            if (msg.method === 'replaceVariables') {
                const err = new Error('revision mismatch');
                /** @type {any} */ (err).code = 'CONFLICT';
                throw err;
            }
            if (msg.method === 'getVariables') {
                throw new Error('SQLite read timeout during CAS refresh');
            }
            return {};
        },
    });
    sbA.eventOn('TAVERN_HELPER_WRITE_ROLLBACK', (p) => rollbacksA.push(plain(p)));
    sbA.updateVariablesWith((d) => { d.n = 999; return d; }, { type: 'chat' });
    assert.equal(sbA.getVariables({ type: 'chat' }).n, 999);
    await sbA.flushVariables();
    assert.equal(sbA.getVariables({ type: 'chat' }).n, 10, 'must roll back to base after getVariables failure');
    assert.equal(rollbacksA.length, 1);
    // Subsequent authoritative mirrorSync must NOT be clobbered by any ghost pendingOp
    portA.postMessage({ type: 'mirrorSync', scope: 'chat', scopeKey: 'chat:chat-cas-a', revision: 2, variables: { n: 20 } });
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(sbA.getVariables({ type: 'chat' }).n, 20);

    // 2. Conflict followed by updater throw on retry must roll back to refreshed server state (n=11)
    let runs = 0;
    const { sandbox: sbB } = createSandboxVm({
        scopeContext: { chatKey: 'chat-cas-b' },
        initialMirror: { revision: 1, chatKey: 'chat-cas-b', variables: { chat: { n: 10 } } },
        rpcHandler(msg) {
            if (msg.method === 'replaceVariables') throw new Error('conflict: revision mismatch');
            if (msg.method === 'getVariables') {
                return { __ttVarResult: true, scope: 'chat', scopeKey: 'chat:chat-cas-b', revision: 2, variables: { n: 11 } };
            }
            return {};
        },
    });
    sbB.updateVariablesWith((d) => {
        runs += 1;
        if (runs === 2) throw new Error('updater exploded on retry');
        d.n = 777;
        return d;
    }, { type: 'chat' });
    await sbB.flushVariables();
    assert.equal(runs, 2);
    assert.equal(sbB.getVariables({ type: 'chat' }).n, 11, 'must settle pendingOp and reflect refreshed base state');

    // 3. Exhausted CAS retries must also clear pendingOps cleanly
    let attempts = 0;
    const { sandbox: sbC } = createSandboxVm({
        scopeContext: { chatKey: 'chat-cas-c' },
        initialMirror: { revision: 1, chatKey: 'chat-cas-c', variables: { chat: { n: 1 } } },
        rpcHandler(msg) {
            if (msg.method === 'replaceVariables') { attempts += 1; throw new Error('revision mismatch'); }
            if (msg.method === 'getVariables') {
                return { __ttVarResult: true, scope: 'chat', scopeKey: 'chat:chat-cas-c', revision: attempts + 1, variables: { n: attempts + 1 } };
            }
            return {};
        },
    });
    await assert.rejects(
        () => sbC.updateVariablesWith(async (d) => { d.n += 100; return d; }, { type: 'chat' }),
        /revision mismatch/,
    );
    assert.equal(attempts, 4);
    assert.equal(sbC.getVariables({ type: 'chat' }).n, 4, 'exhausted CAS retries must not leave ghost +100 pendingOp');
});

test('P1-R3-12: invalid replaceWorldbook payloads throw, host enforces script data_json authorization, and controller isolates script broadcasts', async () => {
    // 1. Prelude rejects non-array replaceWorldbook / createOrReplaceWorldbook without issuing RPC
    const preludeRpcs = [];
    const { sandbox } = createSandboxVm({
        rpcHandler(msg) {
            preludeRpcs.push(msg);
            if (msg.method === 'getLorebookEntries') return [{ uid: 1, content: 'keep' }];
            return [];
        },
    });
    for (const bad of [null, undefined, 'bad', 123, { uid: 1 }]) {
        assert.throws(() => sandbox.replaceWorldbook('Book', bad), TypeError);
        await assert.rejects(() => sandbox.createOrReplaceWorldbook('Book', bad), TypeError);
    }
    await assert.rejects(() => sandbox.updateWorldbookWith('Book', () => null), TypeError);
    assert.equal(preludeRpcs.filter((m) => m.method === 'replaceWorldbook' || m.method === 'createOrReplaceWorldbook').length, 0);

    // 2. Host RPC dispatcher rejects invalid replaceWorldbook AND enforces strict script variable ownership
    const bridgeCalls = [];
    const mockBridge = /** @type {any} */ ({
        replaceWorldbook: async (b, e) => { bridgeCalls.push(['replaceWorldbook', b, e]); return e; },
        createOrReplaceWorldbook: async (b, e) => { bridgeCalls.push(['createOrReplaceWorldbook', b, e]); return e; },
        getVariables: async (_ctx, opt) => { bridgeCalls.push(['getVariables', opt]); return { scope: 'script', variables: { ok: 1 }, revision: 1 }; },
        replaceVariables: async (_ctx, vars, opt) => { bridgeCalls.push(['replaceVariables', opt, vars]); return { scope: 'script', variables: vars, revision: 2 }; },
        insertOrAssignVariables: async (_ctx, vars, opt) => { bridgeCalls.push(['insertOrAssignVariables', opt]); return { scope: 'script', variables: vars, revision: 2 }; },
        insertVariables: async (_ctx, vars, opt) => { bridgeCalls.push(['insertVariables', opt]); return { scope: 'script', variables: vars, revision: 2 }; },
        deleteVariable: async (_ctx, _path, opt) => { bridgeCalls.push(['deleteVariable', opt]); return { scope: 'script', variables: {}, revision: 2, deleteOccurred: true }; },
    });

    const floorDispatch = createSandboxRpcDispatcher({
        getContext: () => ({ characterId: 'Alice', stableChatId: 'chat-1' }),
        bridge: mockBridge,
        activeFloorGenerations: new Set(),
        activeAudioClips: new Map(),
        getHostPort: () => null,
        isDisposed: () => false,
        withSuppressedEcho: (fn) => fn(),
        pushContextSnapshot: async () => {},
    });

    for (const bad of [null, undefined, 'bad', {}]) {
        await assert.rejects(() => floorDispatch('replaceWorldbook', { book: 'B', entries: bad }), TypeError);
        await assert.rejects(() => floorDispatch('createOrReplaceWorldbook', { book: 'B', entries: bad }), TypeError);
    }
    // Floor sandbox MUST NOT read/write any script data_json
    for (const [method, params] of [
        ['getVariables', { option: { scope: 'script', script_scope_kind: 'global', script_id: 'secret' } }],
        ['replaceVariables', { variables: { pwn: 1 }, option: { type: 'script', script_id: 'secret', script_scope_kind: 'character', script_owner_id: 'Alice' } }],
        ['insertOrAssignVariables', { variables: { pwn: 1 }, option: { scope: 'script', script_id: 'secret' } }],
        ['insertVariables', { variables: { pwn: 1 }, option: { scope: 'script', script_id: 'secret' } }],
        ['deleteVariable', { path: 'token', option: { scope: 'script', script_scope_kind: 'global', script_id: 'secret' } }],
    ]) {
        await assert.rejects(() => floorDispatch(method, params), { code: 'TAVERN_HELPER_SANDBOX_VIOLATION' });
    }
    assert.equal(bridgeCalls.length, 0);

    // Mounted background script B may ONLY access its own (character, Hero, B), and host pins canonical target fields
    const scriptBDispatch = createSandboxRpcDispatcher({
        getContext: () => ({ scriptScopeKind: 'character', scriptOwnerId: 'Hero', scriptId: 'B' }),
        bridge: mockBridge,
        activeFloorGenerations: new Set(),
        activeAudioClips: new Map(),
        getHostPort: () => null,
        isDisposed: () => false,
        withSuppressedEcho: (fn) => fn(),
        pushContextSnapshot: async () => {},
    });
    await assert.rejects(() => scriptBDispatch('getVariables', { option: { scope: 'script', script_id: 'A' } }), { code: 'TAVERN_HELPER_SANDBOX_VIOLATION' });
    await assert.rejects(() => scriptBDispatch('replaceVariables', { variables: { x: 1 }, option: { scope: 'script', script_scope_kind: 'character', script_owner_id: 'Other', script_id: 'B' } }), { code: 'TAVERN_HELPER_SANDBOX_VIOLATION' });
    await assert.rejects(() => scriptBDispatch('deleteVariable', { path: 'k', option: { scope: 'script', script_scope_kind: 'global', script_id: 'G1' } }), { code: 'TAVERN_HELPER_SANDBOX_VIOLATION' });

    await scriptBDispatch('replaceVariables', { variables: { mine: true }, option: { type: 'script' } });
    assert.equal(bridgeCalls.length, 1);
    assert.equal(bridgeCalls[0][1].scope, 'script');
    assert.equal(bridgeCalls[0][1].scriptScopeKind, 'character');
    assert.equal(bridgeCalls[0][1].scriptOwnerId, 'Hero');
    assert.equal(bridgeCalls[0][1].scriptId, 'B');
    assert.equal('script_scope_kind' in bridgeCalls[0][1], false);
    assert.equal('script_owner_id' in bridgeCalls[0][1], false);
    assert.equal('script_id' in bridgeCalls[0][1], false);
    assert.equal('type' in bridgeCalls[0][1], false);

    // 3. Host controller drops foreign script mirrorSync broadcasts before crossing MessagePort
    await withMockDomHost(async ({ container, completeHandshake }) => {
        const listeners = new Set();
        const bridge = /** @type {any} */ ({
            onMirrorSync: (fn) => { listeners.add(fn); return () => listeners.delete(fn); },
        });
        const floorHandle = mountTavernHelperSandbox({ container, html: '<div></div>', context: { stableChatId: 'c1' }, bridge, headless: true });
        const floorPort = completeHandshake(floorHandle.iframe);
        const scriptBHandle = mountTavernHelperSandbox({
            container, html: '<div></div>',
            context: { stableChatId: 'c1', scriptScopeKind: 'character', scriptOwnerId: 'Hero', scriptId: 'B' },
            bridge, headless: true,
        });
        const scriptBPort = completeHandshake(scriptBHandle.iframe);

        const keyA = `script:${encodeScriptInstanceKey('character', 'Hero', 'A')}`;
        const keyB = `script:${encodeScriptInstanceKey('character', 'Hero', 'B')}`;
        for (const fn of listeners) {
            fn({ scope: 'script', scopeKey: keyA, revision: 2, variables: { secret: 'A' } });
            fn({ scope: 'script', scopeKey: keyB, revision: 3, variables: { secret: 'B' } });
            fn({ scope: 'chat', scopeKey: 'chat:c1', revision: 4, variables: { shared: 1 } });
        }
        floorHandle.dispose();
        scriptBHandle.dispose();

        const floorSyncs = floorPort.sent.filter((m) => m.type === 'mirrorSync');
        const scriptBSyncs = scriptBPort.sent.filter((m) => m.type === 'mirrorSync');
        assert.deepEqual(floorSyncs.map((m) => m.scopeKey), ['chat:c1'], 'floor sandbox must NEVER receive any script mirrorSync');
        assert.deepEqual(scriptBSyncs.map((m) => m.scopeKey), [keyB, 'chat:c1'], 'script B must ONLY receive its own script mirrorSync');
    });
});

test('P2-R3-01 & P2-R3-02: stable characterId in avatar & regex calls, real isCharacterTavernRegexesEnabled, and allEnabledButtons composite key + rollback', async () => {
    const rpcCalls = [];
    let failButtons = false;
    const keyGlobalShared = encodeScriptInstanceKey('global', '', 'shared');
    const keyCharShared = encodeScriptInstanceKey('character', 'Alice_2', 'shared');

    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: {
            chatKey: 'chat-p2',
            characterId: 'Alice_2',
            characterName: 'Alice',
            scriptScopeKind: 'character',
            scriptOwnerId: 'Alice_2',
            scriptId: 'shared',
        },
        initialContext: {
            name2: 'Alice',
            characterRegexesEnabled: false,
        },
        initialMirror: {
            revision: 1,
            scriptMeta: {
                scriptScopeKind: 'character',
                scriptOwnerId: 'Alice_2',
                scriptId: 'shared',
                scriptName: 'Char Shared',
                buttons: [{ name: 'OldBtn', visible: true }],
                allEnabledButtons: {
                    [keyGlobalShared]: [{ name: 'GlobalBtn', visible: true }],
                    [keyCharShared]: [{ name: 'OldBtn', visible: true }],
                },
            },
        },
        rpcHandler(msg) {
            rpcCalls.push(msg);
            if (msg.method === 'replaceScriptButtons' && failButtons) {
                throw new Error('button persistence rejected');
            }
            if (msg.method === 'getTavernRegexes') return [];
            return { ok: true };
        },
    });

    // 1. Stable characterId preferred over characterName/name2
    assert.equal(sandbox.getCharAvatarPath(), '/characters/Alice_2');
    assert.equal(sandbox.getCharAvatarPath('current'), '/characters/Alice_2');
    assert.equal(sandbox.getCharAvatarPath('Bob.png'), '/characters/Bob.png');

    await sandbox.getTavernRegexes({ scope: 'scoped' });
    await sandbox.replaceTavernRegexes([], { scope: 'scoped' });
    await sandbox.formatAsTavernRegexedString('hi', 1, { scope: 'scoped' });
    assert.equal(rpcCalls.find((m) => m.method === 'getTavernRegexes')?.params.query.characterId, 'Alice_2');
    assert.equal(rpcCalls.find((m) => m.method === 'replaceTavernRegexes')?.params.characterId, 'Alice_2');
    assert.equal(rpcCalls.find((m) => m.method === 'formatAsTavernRegexedString')?.params.request.characterId, 'Alice_2');

    // 2. Real isCharacterTavernRegexesEnabled tracks snapshot/mirror flag
    assert.equal(sandbox.isCharacterTavernRegexesEnabled(), false);
    hostPort.postMessage({ type: 'context_sync', transportSeq: 1, snapshot: { revision: 2, characterRegexesEnabled: true } });
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(sandbox.isCharacterTavernRegexesEnabled(), true);
    hostPort.postMessage({ type: 'context_sync', transportSeq: 2, snapshot: { revision: 3, characterRegexesEnabled: false } });
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(sandbox.isCharacterTavernRegexesEnabled(), false);

    // 3. replaceScriptButtons uses composite key without clobbering sibling/bare alias, and rolls back BOTH buttons AND allEnabledButtons on failure
    failButtons = true;
    sandbox.replaceScriptButtons([{ name: 'TransientBtn', visible: true }]);
    const optimisticAll = plain(sandbox.getAllEnabledScriptButtons());
    assert.deepEqual(optimisticAll[keyCharShared], [{ name: 'TransientBtn', visible: true }]);
    assert.deepEqual(optimisticAll[keyGlobalShared], [{ name: 'GlobalBtn', visible: true }]);
    assert.equal('shared' in optimisticAll, false, 'colliding scriptId must NOT create ambiguous bare alias');

    await sandbox.flushVariables();
    assert.deepEqual(plain(sandbox.getScriptButtons()), [{ name: 'OldBtn', visible: true }]);
    const rolledBackAll = plain(sandbox.getAllEnabledScriptButtons());
    assert.deepEqual(rolledBackAll[keyCharShared], [{ name: 'OldBtn', visible: true }], 'allEnabledButtons MUST roll back on RPC failure');
    assert.deepEqual(rolledBackAll[keyGlobalShared], [{ name: 'GlobalBtn', visible: true }]);
});

test('P1-R4-02: non-active tail swipe is isolated from live chat mirror, OOB indices throw RangeError, and mismatched res.scopeKey never pollutes live mirror', async () => {
    const tailChat = [
        { mes: 'm0', swipeId: 0, swipes: ['m0'] },
        { mes: 'm1-s0', swipeId: 0, swipes: ['m1-s0', 'm1-s1'] },
    ];
    // 1. protocol.js resolveCanonicalScopeKey matches exact tail active-swipe & OOB contract
    const ctxTail = { stableChatId: 'chat-tail', lastMessageId: 1, latestSwipeId: 0, chat: tailChat };
    assert.equal(resolveCanonicalScopeKey(ctxTail, { scope: 'chat' }), 'chat:chat-tail');
    assert.equal(resolveCanonicalScopeKey(ctxTail, { scope: 'chat', message_id: 1, swipe_id: 0 }), 'chat:chat-tail');
    assert.equal(resolveCanonicalScopeKey(ctxTail, { scope: 'chat', message_id: 1, swipe_id: 1 }), 'chat:chat-tail:floor:1:1');
    assert.equal(resolveCanonicalScopeKey(ctxTail, { scope: 'chat', swipe_id: 1 }), 'chat:chat-tail:floor:1:1');
    assert.throws(() => resolveCanonicalScopeKey(ctxTail, { scope: 'chat', message_id: 2 }), RangeError);
    assert.throws(() => resolveCanonicalScopeKey(ctxTail, { scope: 'chat', message_id: -3 }), RangeError);
    assert.throws(() => resolveCanonicalScopeKey(ctxTail, { scope: 'chat', message_id: 1, swipe_id: 2 }), RangeError);
    assert.throws(() => resolveCanonicalScopeKey(ctxTail, { scope: 'chat', message_id: 1, swipe_id: -1 }), RangeError);

    // 2. Prelude mirror isolation for non-active tail swipe + OOB RangeError + non-polluting write & res.scopeKey redirect
    const rpcCalls = [];
    let forceRedirectScopeKey = '';
    const { sandbox } = createSandboxVm({
        scopeContext: { chatKey: 'chat-tail', messageId: 1, swipeId: 0, lastMessageId: 1, latestSwipeId: 0 },
        initialMirror: {
            revision: 1,
            chatKey: 'chat-tail',
            messageId: 1,
            swipeId: 0,
            lastMessageId: 1,
            latestSwipeId: 0,
            chat: tailChat,
            variables: {
                chat: { route: 'active-s0', hp: 100 },
                byScopeKey: {
                    'chat:chat-tail:floor:1:1': { route: 'inactive-s1', hp: 40 },
                },
            },
        },
        rpcHandler(msg) {
            rpcCalls.push(msg);
            const targetKey = forceRedirectScopeKey || resolveCanonicalScopeKey(ctxTail, msg.params.option);
            return {
                __ttVarResult: true,
                scope: 'chat',
                scopeKey: targetKey,
                revision: 2,
                variables: msg.params.variables ?? { route: 'inactive-s1', hp: 40 },
            };
        },
    });

    // Active swipe 0 reads live mirror; non-active swipe 1 reads isolated chat:chat-tail:floor:1:1!
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { route: 'active-s0', hp: 100 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat', message_id: 1, swipe_id: 0 })), { route: 'active-s0', hp: 100 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat', message_id: 1, swipe_id: 1 })), { route: 'inactive-s1', hp: 40 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat', swipe_id: 1 })), { route: 'inactive-s1', hp: 40 });

    // OOB message_id and swipe_id MUST throw RangeError (never clamp or silently read live!)
    assert.throws(() => sandbox.getVariables({ type: 'chat', message_id: 2 }), RangeError);
    assert.throws(() => sandbox.getVariables({ type: 'chat', message_id: -3 }), RangeError);
    assert.throws(() => sandbox.getVariables({ type: 'chat', message_id: 1, swipe_id: 2 }), RangeError);
    assert.throws(() => sandbox.getVariables({ type: 'chat', message_id: 1, swipe_id: -1 }), RangeError);

    // Writing to non-active swipe 1 MUST NOT pollute live chat:chat-tail or SillyTavern.getContext().variables
    sandbox.replaceVariables({ route: 'inactive-s1-edited', hp: 15 }, { type: 'chat', message_id: 1, swipe_id: 1 });
    await sandbox.flushVariables();
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { route: 'active-s0', hp: 100 });
    assert.deepEqual(jsonPlain(sandbox.SillyTavern.getContext().variables), { route: 'active-s0', hp: 100 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat', message_id: 1, swipe_id: 1 })), { route: 'inactive-s1-edited', hp: 15 });

    // Even if server settles an optimistic write under a DIFFERENT authoritative res.scopeKey, live key is cleaned up and never polluted!
    forceRedirectScopeKey = 'chat:chat-tail:floor:1:1';
    sandbox.replaceVariables({ route: 'redirected-to-s1', hp: 1 }, { type: 'chat' });
    await sandbox.flushVariables();
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { route: 'active-s0', hp: 100 }, 'live chat mirror must NOT be polluted by redirected res.scopeKey');
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat', message_id: 1, swipe_id: 1 })), { route: 'redirected-to-s1', hp: 1 });
});

test('P1-R4-03: host blocks cross-script VARIABLES_UPDATED events and strips foreign script private data from getScriptTrees/replaceScriptTrees', async () => {
    // 1. Side-channel 1: VARIABLES_UPDATED event filtering on wildcard bridge subscription
    await withMockDomHost(async ({ container, completeHandshake }) => {
        const wildcardHandlers = new Set();
        const bridge = /** @type {any} */ ({
            subscribeEvents: (_type, fn) => { wildcardHandlers.add(fn); return () => wildcardHandlers.delete(fn); },
        });
        const floorHandle = mountTavernHelperSandbox({ container, html: '<div></div>', context: { stableChatId: 'c1' }, bridge, headless: true });
        const floorPort = completeHandshake(floorHandle.iframe);
        const scriptBHandle = mountTavernHelperSandbox({
            container, html: '<div></div>',
            context: { stableChatId: 'c1', scriptScopeKind: 'character', scriptOwnerId: 'Hero', scriptId: 'B' },
            bridge, headless: true,
        });
        const scriptBPort = completeHandshake(scriptBHandle.iframe);

        const keyA = `script:${encodeScriptInstanceKey('character', 'Hero', 'A')}`;
        const keyB = `script:${encodeScriptInstanceKey('character', 'Hero', 'B')}`;
        const emit = (type, args) => { for (const fn of wildcardHandlers) fn({ type, args }); };

        emit('VARIABLES_UPDATED', [{ apiKey: 'secret-A' }, 'script', { scopeKey: keyA, revision: 1 }]);
        emit('variables_updated', [{ apiKey: 'secret-A-lower' }, 'script', { scopeKey: keyA, revision: 2 }]);
        emit('VARIABLES_UPDATED', [{ apiKey: 'secret-B' }, 'script', { scopeKey: keyB, revision: 3 }]);
        emit('VARIABLES_UPDATED', [{ apiKey: 'missing-meta' }, 'script']);
        emit('VARIABLES_UPDATED', [{ hp: 50 }, 'chat', { scopeKey: 'chat:c1', revision: 4 }]);

        floorHandle.dispose();
        scriptBHandle.dispose();

        const floorEvents = floorPort.sent.filter((m) => m.type === 'event');
        const scriptBEvents = scriptBPort.sent.filter((m) => m.type === 'event');
        assert.deepEqual(floorEvents.map((e) => e.args[1]), ['chat'], 'floor sandbox must NEVER receive any script VARIABLES_UPDATED event');
        assert.deepEqual(scriptBEvents.map((e) => [e.args[1], e.args[2]?.scopeKey]), [['script', keyB], ['chat', 'chat:c1']], 'script B must ONLY receive its own script event + non-script events');
    });

    // 2. Side-channel 2: getScriptTrees & replaceScriptTrees strip private `data` from other scripts
    const sampleTrees = [
        { id: 'A', scopeKind: 'character', ownerId: 'Alice', name: 'Script A', buttons: [{ name: 'RunA', visible: true }], data: { secretToken: 'A-secret' } },
        { id: 'B', scopeKind: 'character', ownerId: 'Alice', name: 'Script B', buttons: [{ name: 'RunB', visible: true }], data: { secretToken: 'B-secret' } },
    ];
    const mockBridge = /** @type {any} */ ({
        listScopeScripts: async () => structuredClone(sampleTrees),
        replaceScopeScripts: async (_scope, _owner, scripts) => structuredClone(scripts),
    });

    // Floor sandbox sees buttons/metadata for discovery, ZERO private `data` for any script
    const floorDispatch = createSandboxRpcDispatcher({
        getContext: () => ({ characterId: 'Alice', stableChatId: 'c1' }),
        bridge: mockBridge,
        activeFloorGenerations: new Set(), activeAudioClips: new Map(),
        getHostPort: () => null, isDisposed: () => false,
        withSuppressedEcho: (fn) => fn(), pushContextSnapshot: async () => {},
    });
    const floorTrees = await floorDispatch('getScriptTrees', {});
    assert.deepEqual(floorTrees.map((s) => ({ id: s.id, buttons: s.buttons, data: s.data })), [
        { id: 'A', buttons: [{ name: 'RunA', visible: true }], data: {} },
        { id: 'B', buttons: [{ name: 'RunB', visible: true }], data: {} },
    ]);

    // Script B sees ONLY its own `data`, while sibling Script A's `data` is stripped to `{}`
    const scriptBDispatch = createSandboxRpcDispatcher({
        getContext: () => ({ characterId: 'Alice', scriptScopeKind: 'character', scriptOwnerId: 'Alice', scriptId: 'B' }),
        bridge: mockBridge,
        activeFloorGenerations: new Set(), activeAudioClips: new Map(),
        getHostPort: () => null, isDisposed: () => false,
        withSuppressedEcho: (fn) => fn(), pushContextSnapshot: async () => {},
    });
    const scriptBTrees = await scriptBDispatch('getScriptTrees', {});
    assert.deepEqual(scriptBTrees.find((s) => s.id === 'A')?.data, {});
    assert.deepEqual(scriptBTrees.find((s) => s.id === 'B')?.data, { secretToken: 'B-secret' });
    const replacedReturn = await scriptBDispatch('replaceScriptTrees', { trees: structuredClone(sampleTrees) });
    assert.deepEqual(replacedReturn.find((s) => s.id === 'A')?.data, {});
    assert.deepEqual(replacedReturn.find((s) => s.id === 'B')?.data, { secretToken: 'B-secret' });
});

test('P1-R4-04: script & variable RPCs emit canonical camelCase-only TavernVariableOptionDto with zero Serde duplicate keys', async () => {
    const receivedOpts = [];
    const mockBridge = /** @type {any} */ ({
        getVariables: async (_ctx, opt) => { receivedOpts.push(['getVariables', opt]); return { scope: opt.scope, variables: {}, revision: 1 }; },
        replaceVariables: async (_ctx, vars, opt) => { receivedOpts.push(['replaceVariables', opt]); return { scope: opt.scope, variables: vars, revision: 2 }; },
        insertOrAssignVariables: async (_ctx, vars, opt) => { receivedOpts.push(['insertOrAssignVariables', opt]); return { scope: opt.scope, variables: vars, revision: 2 }; },
        insertVariables: async (_ctx, vars, opt) => { receivedOpts.push(['insertVariables', opt]); return { scope: opt.scope, variables: vars, revision: 2 }; },
        deleteVariable: async (_ctx, _path, opt) => { receivedOpts.push(['deleteVariable', opt]); return { scope: opt.scope, variables: {}, revision: 2, deleteOccurred: true }; },
    });
    const dispatch = createSandboxRpcDispatcher({
        getContext: () => ({ scriptScopeKind: 'character', scriptOwnerId: 'Hero', scriptId: 'B', stableChatId: 'c1' }),
        bridge: mockBridge,
        activeFloorGenerations: new Set(), activeAudioClips: new Map(),
        getHostPort: () => null, isDisposed: () => false,
        withSuppressedEcho: (fn) => fn(), pushContextSnapshot: async () => {},
    });

    const mixedScriptOpt = { type: 'script', script_scope_kind: 'character', script_owner_id: 'Hero', script_id: 'B', expected_revision: 1 };
    const mixedMsgOpt = { type: 'message', message_id: 2, swipe_id: 1, expected_revision: 3 };
    await dispatch('getVariables', { option: mixedScriptOpt });
    await dispatch('replaceVariables', { variables: { k: 1 }, option: mixedScriptOpt });
    await dispatch('insertOrAssignVariables', { variables: { k: 2 }, option: mixedScriptOpt });
    await dispatch('insertVariables', { variables: { k: 3 }, option: mixedScriptOpt });
    await dispatch('deleteVariable', { path: 'k', option: mixedScriptOpt });
    await dispatch('replaceVariables', { variables: { m: 1 }, option: mixedMsgOpt });

    const forbiddenAliases = ['type', 'message_id', 'swipe_id', 'script_scope_kind', 'script_owner_id', 'script_id', 'extension_id', 'expected_revision'];
    for (const [method, opt] of receivedOpts) {
        for (const alias of forbiddenAliases) {
            assert.equal(alias in opt, false, `${method} must NOT contain duplicate snake_case/type alias "${alias}"`);
        }
    }
    assert.deepEqual(receivedOpts[1][1], {
        scope: 'script',
        scriptScopeKind: 'character',
        scriptOwnerId: 'Hero',
        scriptId: 'B',
        expectedRevision: 1,
    });
    assert.deepEqual(receivedOpts[5][1], {
        scope: 'message',
        messageId: 2,
        swipeId: 1,
        expectedRevision: 3,
    });
});

test('P2-R3-02: two consecutive failed replaceScriptButtons roll back cleanly to initial (NOT first)', async () => {
    const keyChar = encodeScriptInstanceKey('character', 'Alice', 'btn-script');
    /** @type {Array<{ resolve: (v: any) => void; reject: (e: Error) => void }>} */
    const deferreds = [];
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'c1', scriptScopeKind: 'character', scriptOwnerId: 'Alice', scriptId: 'btn-script' },
        initialMirror: {
            revision: 1,
            scriptMeta: {
                scriptScopeKind: 'character',
                scriptOwnerId: 'Alice',
                scriptId: 'btn-script',
                scriptName: 'Btn Script',
                buttons: [{ name: 'initial', visible: true }],
                allEnabledButtons: {
                    [keyChar]: [{ name: 'initial', visible: true }],
                    'btn-script': [{ name: 'initial', visible: true }],
                },
            },
        },
        rpcHandler(msg) {
            if (msg.method === 'replaceScriptButtons') {
                return new Promise((resolve, reject) => deferreds.push({ resolve, reject }));
            }
            return {};
        },
    });

    // Queue 2 consecutive optimistic button writes while both are in flight
    sandbox.replaceScriptButtons([{ name: 'first', visible: true }]);
    sandbox.replaceScriptButtons([{ name: 'second', visible: true }]);
    assert.deepEqual(plain(sandbox.getScriptButtons()), [{ name: 'second', visible: true }]);
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(deferreds.length, 2);

    // Fail BOTH writes in order -> MUST roll back to 'initial' (NEVER stuck on 'first'!)
    deferreds[0].reject(new Error('first write failed'));
    await new Promise((r) => setTimeout(r, 5));
    // While second write is still pending, mirror still shows 'second'
    assert.deepEqual(plain(sandbox.getScriptButtons()), [{ name: 'second', visible: true }]);

    deferreds[1].reject(new Error('second write failed'));
    await sandbox.flushVariables();
    assert.deepEqual(plain(sandbox.getScriptButtons()), [{ name: 'initial', visible: true }], 'must roll back cleanly to initial');
    assert.deepEqual(plain(sandbox.getAllEnabledScriptButtons())[keyChar], [{ name: 'initial', visible: true }]);
    assert.deepEqual(plain(sandbox.getAllEnabledScriptButtons())['btn-script'], [{ name: 'initial', visible: true }]);

    // Also verify write #1 succeeds, write #2 fails -> rolls back to #1 ('confirmed-v1')
    deferreds.length = 0;
    sandbox.replaceScriptButtons([{ name: 'confirmed-v1', visible: true }]);
    sandbox.replaceScriptButtons([{ name: 'transient-v2', visible: true }]);
    await new Promise((r) => setTimeout(r, 10));
    deferreds[0].resolve([{ name: 'confirmed-v1', visible: true }]);
    deferreds[1].reject(new Error('second failed'));
    await sandbox.flushVariables();
    assert.deepEqual(plain(sandbox.getScriptButtons()), [{ name: 'confirmed-v1', visible: true }]);

    // Authoritative mirror_sync advances confirmed baseline cleanly
    deferreds.length = 0;
    sandbox.replaceScriptButtons([{ name: 'will-fail', visible: true }]);
    await new Promise((r) => setTimeout(r, 10));
    hostPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 1,
        mirror: {
            scriptMeta: {
                scriptId: 'btn-script',
                buttons: [{ name: 'server-v3', visible: true }],
                allEnabledButtons: { [keyChar]: [{ name: 'server-v3', visible: true }], 'btn-script': [{ name: 'server-v3', visible: true }] },
            },
        },
    });
    await new Promise((r) => setTimeout(r, 10));
    deferreds[0].reject(new Error('failed after mirror_sync'));
    await sandbox.flushVariables();
    assert.deepEqual(plain(sandbox.getScriptButtons()), [{ name: 'server-v3', visible: true }]);
});

test('P1-R5-02: CAS retry scopeKey migration isolates live chat from redirected floor swipe and strict empty-chat/whitespace OOB throws RangeError', async () => {
    // 1. CAS retry redirecting from live chat:B to chat:B:floor:0:1
    let writeAttempt = 0;
    let rejectSecondWrite;
    let secondWriteStarted;
    const secondWriteReady = new Promise((r) => { secondWriteStarted = r; });
    const floorChat = [
        { mes: 'm0-s0', swipeId: 0, swipes: ['m0-s0', 'm0-s1'] },
        { mes: 'm1', swipeId: 0, swipes: ['m1'] },
    ];
    const { sandbox } = createSandboxVm({
        scopeContext: { chatKey: 'B', lastMessageId: 1, latestSwipeId: 0 },
        initialMirror: {
            revision: 1,
            chatKey: 'B',
            lastMessageId: 1,
            latestSwipeId: 0,
            chat: floorChat,
            variables: {
                chat: { v: 10 },
                byScopeKey: { 'chat:B:floor:0:1': { v: 29 } },
            },
        },
        rpcHandler(msg) {
            if (msg.method === 'replaceVariables') {
                writeAttempt += 1;
                if (writeAttempt === 1) throw new Error('conflict: revision mismatch');
                secondWriteStarted();
                return new Promise((_resolve, reject) => { rejectSecondWrite = reject; });
            }
            if (msg.method === 'getVariables') {
                return {
                    __ttVarResult: true,
                    scope: 'chat',
                    scopeKey: 'chat:B:floor:0:1',
                    revision: 5,
                    variables: { v: 30 },
                };
            }
            return {};
        },
    });

    const rollbacks = [];
    sandbox.eventOn('TAVERN_HELPER_WRITE_ROLLBACK', (p) => rollbacks.push(plain(p)));

    // Sync updateVariablesWith starts optimistically on chat:B ({ v: 11 }), conflicts, redirects to chat:B:floor:0:1 ({ v: 30 } -> { v: 31 })
    const immediate = sandbox.updateVariablesWith((d) => { d.v += 1; return d; }, { type: 'chat' });
    assert.deepEqual(plain(immediate), { v: 11 });

    // Wait for 2nd replaceVariables write to pause in flight
    await secondWriteReady;

    // While 2nd write is paused: live chat:B MUST be restored to { v: 10 } (NOT { v: 31 }!), and floor swipe MUST show optimistic { v: 31 }!
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 10 }, 'live chat:B MUST NOT be polluted by redirected CAS retry');
    assert.deepEqual(jsonPlain(sandbox.SillyTavern.getContext().variables), { v: 10 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat', message_id: 0, swipe_id: 1 })), { v: 31 }, 'redirected floor swipe MUST hold optimistic { v: 31 }');

    // Fail 2nd write -> floor swipe rolls back to confirmed { v: 30 } without polluting live chat:B!
    rejectSecondWrite(new Error('disk full on retry'));
    await sandbox.flushVariables();
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 10 });
    assert.deepEqual(plain(sandbox.getVariables({ type: 'chat', message_id: 0, swipe_id: 1 })), { v: 30 });
    assert.equal(rollbacks.length, 1);
    assert.equal(rollbacks[0].scopeKey, 'chat:B:floor:0:1');
    assert.deepEqual(rollbacks[0].variables, { v: 30 });

    // 2. Strict empty-chat & whitespace / non-integer OOB validation in Prelude and protocol.js
    const { sandbox: emptyByLast } = createSandboxVm({
        scopeContext: { chatKey: 'empty-1', lastMessageId: -1 },
        initialMirror: { revision: 1, chatKey: 'empty-1', lastMessageId: -1, variables: { chat: { ok: 1 } } },
    });
    const { sandbox: emptyByMessages } = createSandboxVm({
        scopeContext: { chatKey: 'empty-2' },
        initialMirror: { revision: 1, chatKey: 'empty-2', messages: [], variables: { chat: { ok: 2 } } },
    });
    for (const sb of [emptyByLast, emptyByMessages]) {
        assert.deepEqual(plain(sb.getVariables({ type: 'chat' })), sb === emptyByLast ? { ok: 1 } : { ok: 2 });
        assert.doesNotThrow(() => sb.getAllVariables());
        for (const badOpt of [
            { type: 'chat', message_id: 0 },
            { type: 'chat', message_id: -1 },
            { type: 'chat', message_id: 1 },
            { type: 'message', message_id: 0 },
            { type: 'chat', swipe_id: 3 },
            { type: 'chat', swipe_id: 0 },
            { type: 'chat', message_id: 'latest', swipe_id: 3 },
            { type: 'message', message_id: 'latest', swipe_id: 0 },
        ]) {
            assert.throws(() => sb.getVariables(badOpt), RangeError, `expected RangeError on empty chat for ${JSON.stringify(badOpt)}`);
        }
    }

    // Single-swipe chat rejects whitespace / empty / decimal / OOB swipe_id & message_id
    const singleSwipeChat = [{ mes: 'only', swipeId: 0, swipes: ['only'] }];
    const { sandbox: singleSwipeSb } = createSandboxVm({
        scopeContext: { chatKey: 'single-1', lastMessageId: 0, latestSwipeId: 0 },
        initialMirror: { revision: 1, chatKey: 'single-1', lastMessageId: 0, latestSwipeId: 0, chat: singleSwipeChat, variables: { chat: { ok: true } } },
    });
    for (const badOpt of [
        { type: 'chat', swipe_id: ' ' },
        { type: 'chat', swipe_id: '' },
        { type: 'chat', swipe_id: '1.5' },
        { type: 'chat', swipe_id: 1.5 },
        { type: 'chat', swipe_id: NaN },
        { type: 'chat', swipe_id: Infinity },
        { type: 'chat', swipe_id: true },
        { type: 'chat', swipe_id: 1 },
        { type: 'chat', message_id: ' ' },
        { type: 'chat', message_id: '' },
        { type: 'chat', message_id: '1.5' },
        { type: 'message', swipe_id: ' ' },
    ]) {
        assert.throws(() => singleSwipeSb.getVariables(badOpt), RangeError, `expected RangeError for ${JSON.stringify(badOpt)}`);
    }

    // protocol.js resolveCanonicalScopeKey enforces identical strict empty-chat & whitespace validation
    for (const ctx of [{ stableChatId: 'e', lastMessageId: -1 }, { stableChatId: 'e', messages: [] }, { stableChatId: 'e', chat: [] }]) {
        assert.throws(() => resolveCanonicalScopeKey(ctx, { scope: 'chat', message_id: 0 }), RangeError);
        assert.throws(() => resolveCanonicalScopeKey(ctx, { scope: 'chat', message_id: -1 }), RangeError);
        assert.throws(() => resolveCanonicalScopeKey(ctx, { scope: 'chat', swipe_id: 3 }), RangeError);
        assert.throws(() => resolveCanonicalScopeKey(ctx, { scope: 'chat', message_id: 'latest', swipe_id: 0 }), RangeError);
    }
    assert.throws(() => resolveCanonicalScopeKey({ stableChatId: 's', chat: singleSwipeChat }, { scope: 'chat', swipe_id: ' ' }), RangeError);
    assert.throws(() => resolveCanonicalScopeKey({ stableChatId: 's', chat: singleSwipeChat }, { scope: 'chat', message_id: ' ' }), RangeError);
});

test('P1-R5-03: replaceScriptTrees forwards preserveForeignDataExceptScriptId and host controller drops spoofed scope/scopeKey fail-closed', async () => {
    // 1. End-to-end unprivileged Script B -> sandbox-rpc-dispatch -> installTavernHelperApi -> IPC replace_scope_scripts
    const ipcRequests = [];
    const api = /** @type {any} */ ({});
    installTavernHelperApi(api, {
        safeInvoke: async (_cmd, args) => {
            ipcRequests.push(args.request);
            return args.request.scripts;
        },
    });
    const sampleTrees = [
        { id: 'script-a', scopeKind: 'character', ownerId: 'Alice', name: 'A', data: {} },
        { id: 'script-b', scopeKind: 'character', ownerId: 'Alice', name: 'B', data: { mine: 1 } },
    ];

    const scriptBDispatch = createSandboxRpcDispatcher({
        getContext: () => ({ characterId: 'Alice', scriptScopeKind: 'character', scriptOwnerId: 'Alice', scriptId: 'script-b' }),
        bridge: api.tavernHelper,
        activeFloorGenerations: new Set(), activeAudioClips: new Map(),
        getHostPort: () => null, isDisposed: () => false,
        withSuppressedEcho: (fn) => fn(), pushContextSnapshot: async () => {},
    });
    await scriptBDispatch('replaceScriptTrees', { trees: structuredClone(sampleTrees) });
    assert.equal(ipcRequests.at(-1)?.action, 'replace_scope_scripts');
    assert.equal(ipcRequests.at(-1)?.preserveForeignDataExceptScriptId, 'script-b');

    // Floor iframe (no mounted scriptId) preserves ALL scripts' private data (empty string)
    const floorDispatch = createSandboxRpcDispatcher({
        getContext: () => ({ characterId: 'Alice', stableChatId: 'c1' }),
        bridge: api.tavernHelper,
        activeFloorGenerations: new Set(), activeAudioClips: new Map(),
        getHostPort: () => null, isDisposed: () => false,
        withSuppressedEcho: (fn) => fn(), pushContextSnapshot: async () => {},
    });
    await floorDispatch('replaceScriptTrees', { trees: structuredClone(sampleTrees) });
    assert.equal(ipcRequests.at(-1)?.preserveForeignDataExceptScriptId, '');

    // Explicitly authorized manager omits preserveForeignDataExceptScriptId
    const managerDispatch = createSandboxRpcDispatcher({
        getContext: () => ({ characterId: 'Alice', scriptScopeKind: 'character', scriptOwnerId: 'Alice', scriptId: 'script-b' }),
        allowScriptManagementScopes: ['character:Alice'],
        bridge: api.tavernHelper,
        activeFloorGenerations: new Set(), activeAudioClips: new Map(),
        getHostPort: () => null, isDisposed: () => false,
        withSuppressedEcho: (fn) => fn(), pushContextSnapshot: async () => {},
    });
    await managerDispatch('replaceScriptTrees', { trees: structuredClone(sampleTrees) });
    assert.equal('preserveForeignDataExceptScriptId' in ipcRequests.at(-1), false);

    // 2. Host controller unified fail-closed filter drops spoofed { scope: 'chat', scopeKey: 'script:foreign' } on BOTH onMirrorSync and VARIABLES_UPDATED
    await withMockDomHost(async ({ container, completeHandshake }) => {
        const mirrorListeners = new Set();
        const eventListeners = new Set();
        const bridge = /** @type {any} */ ({
            onMirrorSync: (fn) => { mirrorListeners.add(fn); return () => mirrorListeners.delete(fn); },
            subscribeEvents: (_t, fn) => { eventListeners.add(fn); return () => eventListeners.delete(fn); },
        });
        const scriptBHandle = mountTavernHelperSandbox({
            container, html: '<div></div>',
            context: { stableChatId: 'c1', scriptScopeKind: 'character', scriptOwnerId: 'Hero', scriptId: 'B' },
            bridge, headless: true,
        });
        const port = completeHandshake(scriptBHandle.iframe);
        const ownKey = `script:${encodeScriptInstanceKey('character', 'Hero', 'B')}`;

        for (const fn of mirrorListeners) {
            fn({ scope: 'chat', scopeKey: 'script:foreign', revision: 2, variables: { secret: 1 } });
            fn({ scope: 'script', scopeKey: ownKey, revision: 3, variables: { mine: 2 } });
            fn({ scope: 'chat', scopeKey: 'chat:c1', revision: 4, variables: { shared: 3 } });
        }
        for (const fn of eventListeners) {
            fn({ type: 'VARIABLES_UPDATED', args: [{ secret: 1 }, 'chat', { scopeKey: 'script:foreign' }] });
            fn({ type: 'VARIABLES_UPDATED', args: [{ shared: 3 }, 'chat', { scopeKey: 'chat:c1' }] });
        }
        scriptBHandle.dispose();

        assert.deepEqual(port.sent.filter((m) => m.type === 'mirrorSync').map((m) => m.scopeKey), [ownKey, 'chat:c1']);
        assert.deepEqual(port.sent.filter((m) => m.type === 'event').map((m) => m.args[2]?.scopeKey), ['chat:c1']);
    });
});

test('hostWriteQueue serializes chat mutations FIFO without blocking on post-write context_sync snapshots', async () => {
    const order = [];
    let snapshotCall = 0;
    let releaseFirstMutation;
    let releaseStaleSnapshot;
    const makeSnapshot = (mes) => ({
        chat: [{ mes }], characters: [{ name: 'Alice' }], characterId: 'Alice', groupId: null,
        name1: 'Traveler', name2: 'Alice', chatId: 'chat-order', chatMetadata: {}, variables: { hp: 100 },
    });

    await withWiredControllerAndPrelude(
        {
            context: { chatRef: { kind: 'character', characterId: 'Alice', fileName: 'chat-order.jsonl' }, characterName: 'Alice' },
            bridge: /** @type {any} */ ({
                createChatMessages: async (_ctx, messages) => {
                    const label = messages[0]?.message;
                    order.push(`start:${label}`);
                    if (label === 'm1') await new Promise((r) => { releaseFirstMutation = r; });
                    order.push(`end:${label}`);
                    return messages.map((m, idx) => ({ messageId: idx, message: m.message }));
                },
                getContextSnapshot: () => {
                    snapshotCall += 1;
                    if (snapshotCall === 1) return Promise.resolve(makeSnapshot('initial-v0'));
                    if (snapshotCall === 2) return new Promise((resolve) => { releaseStaleSnapshot = resolve; });
                    queueMicrotask(() => releaseStaleSnapshot?.(makeSnapshot('stale-v1')));
                    return Promise.resolve(makeSnapshot('fresh-v2'));
                },
            }),
        },
        async ({ sandbox, completeHandshake, flush }) => {
            completeHandshake();
            await flush();

            const p1 = sandbox.createChatMessages([{ role: 'user', message: 'm1' }]);
            const p2 = sandbox.createChatMessages([{ role: 'user', message: 'm2' }]);
            await flush();

            // While m1 mutation is still in flight, hostWriteQueue MUST hold m2 strictly behind m1.
            assert.deepEqual(order, ['start:m1']);

            // Releasing m1 mutation starts snapshot #2 (pending) and MUST release hostWriteQueue for m2!
            releaseFirstMutation();
            await Promise.all([p1, p2]);

            assert.deepEqual(order, ['start:m1', 'end:m1', 'start:m2', 'end:m2']);
            assert.equal(snapshotCall, 3);
            assert.equal(sandbox.SillyTavern.getContext().chat[0]?.mes, 'fresh-v2');
        },
    );
});

test('A-10: ordered writes preserve strict FIFO rpc_res delivery under reversed snapshots and produce zero unhandled rejections on dispose, port throws, and onViolation throws', async () => {
    const unhandledRejections = [];
    const onUnhandledRejection = (reason) => {
        unhandledRejections.push(reason);
    };
    process.on('unhandledRejection', onUnhandledRejection);

    try {
        // Part 1: Out-of-order post-write snapshots (write #2 snapshot completes well BEFORE write #1 snapshot)
        // MUST NOT deadlock writes, MUST NOT let stale snapshot overwrite fresh snapshot, and MUST deliver rpc_res strictly FIFO!
        {
            const execOrder = [];
            const resolveOrder = [];
            let snapshotCall = 0;
            let releaseStaleSnapshot = null;
            const makeSnapshot = (mes) => ({
                chat: [{ mes }], characters: [{ name: 'Alice' }], characterId: 'Alice', groupId: null,
                name1: 'Traveler', name2: 'Alice', chatId: 'chat-a10-fifo', chatMetadata: {}, variables: { hp: 100 },
            });

            await withWiredControllerAndPrelude(
                {
                    context: { chatRef: { kind: 'character', characterId: 'Alice', fileName: 'chat-a10-fifo.jsonl' }, characterName: 'Alice' },
                    bridge: /** @type {any} */ ({
                        createChatMessages: async (_ctx, messages) => {
                            const label = messages[0]?.message;
                            execOrder.push(`start:${label}`);
                            await Promise.resolve();
                            execOrder.push(`end:${label}`);
                            return messages.map((m, idx) => ({ messageId: label === 'm1' ? 10 + idx : 20 + idx, message: m.message }));
                        },
                        getContextSnapshot: () => {
                            snapshotCall += 1;
                            if (snapshotCall === 1) return Promise.resolve(makeSnapshot('initial-v0'));
                            if (snapshotCall === 2) {
                                return new Promise((resolve) => {
                                    releaseStaleSnapshot = resolve;
                                });
                            }
                            // Snapshot #3 resolves immediately, while Snapshot #2 is released much later via macrotask timer!
                            setTimeout(() => releaseStaleSnapshot?.(makeSnapshot('stale-v1')), 15);
                            return Promise.resolve(makeSnapshot('fresh-v2'));
                        },
                    }),
                },
                async ({ sandbox, completeHandshake, sentToVm, sentToHost, flush }) => {
                    completeHandshake();
                    await flush();

                    const p1 = sandbox.createChatMessages([{ role: 'user', message: 'm1' }]).then((res) => {
                        resolveOrder.push('m1');
                        return res;
                    });
                    const p2 = sandbox.createChatMessages([{ role: 'user', message: 'm2' }]).then((res) => {
                        resolveOrder.push('m2');
                        return res;
                    });

                    const [r1, r2] = await Promise.all([p1, p2]);
                    await flush();

                    assert.deepEqual(execOrder, ['start:m1', 'end:m1', 'start:m2', 'end:m2']);
                    assert.deepEqual(resolveOrder, ['m1', 'm2'], 'client promises MUST resolve strictly FIFO even when snapshot #3 finishes before snapshot #2');
                    assert.equal(r1[0].message, 'm1');
                    assert.equal(r2[0].message, 'm2');

                    const createRpcIds = sentToHost.filter((m) => m.type === 'rpc' && m.method === 'createChatMessages').map((m) => m.id);
                    const rpcResIds = sentToVm.filter((m) => m.type === 'rpc_res' && createRpcIds.includes(m.id)).map((m) => m.id);
                    assert.deepEqual(rpcResIds, createRpcIds, 'rpc_res packets MUST be sent in exact FIFO order');
                    assert.equal(sandbox.SillyTavern.getContext().chat[0]?.mes, 'fresh-v2', 'stale snapshot #2 MUST NOT overwrite fresh snapshot #3');
                },
            );
        }

        // Part 2: Non-cloneable RPC result falls back to clone-safe error rpc_res without breaking FIFO or leaking rejections
        {
            const resolveOrder = [];
            await withWiredControllerAndPrelude(
                {
                    context: { chatRef: { kind: 'character', characterId: 'Alice', fileName: 'chat-a10-clone.jsonl' }, characterName: 'Alice' },
                    bridge: /** @type {any} */ ({
                        createChatMessages: async (_ctx, messages) => {
                            const label = messages[0]?.message;
                            if (label === 'uncloneable') {
                                return [{ messageId: 1, badFn: () => 'cannot-structured-clone' }];
                            }
                            return [{ messageId: 2, message: label }];
                        },
                        getContextSnapshot: () => Promise.resolve({
                            chat: [{ mes: 'ok' }], characters: [{ name: 'Alice' }], characterId: 'Alice', groupId: null,
                            name1: 'Traveler', name2: 'Alice', chatId: 'chat-a10-clone', chatMetadata: {}, variables: {},
                        }),
                    }),
                },
                async ({ sandbox, completeHandshake, flush }) => {
                    completeHandshake();
                    await flush();

                    const p1 = sandbox.createChatMessages([{ role: 'user', message: 'uncloneable' }]).then(
                        () => { resolveOrder.push('unexpected-ok-1'); },
                        (err) => { resolveOrder.push(`err-1:${err.message}`); },
                    );
                    const p2 = sandbox.createChatMessages([{ role: 'user', message: 'valid-2' }]).then((res) => {
                        resolveOrder.push(`ok-2:${res[0]?.message}`);
                    });

                    await Promise.all([p1, p2]);
                    await flush();
                    assert.equal(resolveOrder.length, 2);
                    assert.match(resolveOrder[0], /^err-1:Failed to serialize RPC response:/);
                    assert.equal(resolveOrder[1], 'ok-2:valid-2');
                },
            );
        }

        // Part 3: Failing port.postMessage (including fallback), throwing sync & async onViolation callbacks,
        // and dispose() racing with pending/rejecting snapshots & queued writes -> ZERO unhandled rejections!
        {
            let throwOnAllHostPosts = false;
            let violationCallCount = 0;
            let rejectPendingSnapshot = null;
            let releasePendingWrite = null;
            let snapshotIndex = 0;

            await withMockDomHost(
                async ({ container, completeHandshake }) => {
                    const handle = mountTavernHelperSandbox({
                        container,
                        html: '<div></div>',
                        headless: true,
                        context: { chatRef: { kind: 'character', characterId: 'Alice', fileName: 'chat-a10-faults.jsonl' }, characterName: 'Alice' },
                        bridge: /** @type {any} */ ({
                            createChatMessages: async (_ctx, messages) => {
                                if (messages[0]?.message === 'm-block') {
                                    await new Promise((resolve) => { releasePendingWrite = resolve; });
                                }
                                return [{ messageId: 1, message: messages[0]?.message ?? '' }];
                            },
                            getContextSnapshot: () => {
                                snapshotIndex += 1;
                                if (snapshotIndex === 1) return Promise.reject(new Error('initial snapshot failed'));
                                if (snapshotIndex === 2) {
                                    return new Promise((_resolve, reject) => {
                                        rejectPendingSnapshot = reject;
                                    });
                                }
                                return Promise.reject(new Error('late snapshot failed'));
                            },
                        }),
                        onViolation: () => {
                            violationCallCount += 1;
                            if (violationCallCount % 2 === 1) {
                                throw new Error('sync onViolation failure');
                            }
                            return /** @type {any} */ (Promise.reject(new Error('async onViolation failure')));
                        },
                    });

                    const hostPortRef = completeHandshake(handle.iframe);
                    await new Promise((r) => setTimeout(r, 20));
                    assert.ok(hostPortRef && typeof hostPortRef.onmessage === 'function');

                    // Trigger sync + async throwing onViolation via unwired saveChat violation & failing port.postMessage
                    throwOnAllHostPosts = true;
                    hostPortRef.onmessage({ data: { type: 'rpc', id: 101, method: 'saveChat', orderedWrite: true, contextEpoch: 0, params: {} } });
                    hostPortRef.onmessage({ data: { type: 'violation', code: 'CUSTOM_ERR', message: 'boom', operation: 'test' } });
                    hostPortRef.onmessage({ data: { type: 'rpc', id: 102, method: 'createChatMessages', orderedWrite: true, contextEpoch: 0, params: { messages: [{ role: 'user', message: 'm-fast' }] } } });
                    hostPortRef.onmessage({ data: { type: 'rpc', id: 103, method: 'createChatMessages', orderedWrite: true, contextEpoch: 0, params: { messages: [{ role: 'user', message: 'm-block' }] } } });
                    hostPortRef.onmessage({ data: { type: 'rpc', id: 104, method: 'createChatMessages', orderedWrite: true, contextEpoch: 0, params: { messages: [{ role: 'user', message: 'm-queued' }] } } });
                    await new Promise((r) => setTimeout(r, 20));

                    // Dispose mid-flight while snapshot #2 and write m-block / m-queued are pending, then reject/release them
                    handle.dispose();
                    rejectPendingSnapshot?.(new Error('snapshot rejected after dispose'));
                    releasePendingWrite?.();
                    await new Promise((r) => setTimeout(r, 30));

                    assert.ok(violationCallCount >= 2, 'both sync and async throwing onViolation paths must have been exercised');
                },
                {
                    onHostPortPostMessage() {
                        if (throwOnAllHostPosts) {
                            throw new Error('port closed / postMessage failure');
                        }
                    },
                },
            );
        }

        // Flush a final macrotask turn to ensure Node fires any delayed unhandledRejection hooks.
        await new Promise((r) => setTimeout(r, 30));
        assert.deepEqual(unhandledRejections, [], 'MUST have zero unhandled Promise rejections across all fault paths');
    } finally {
        process.off('unhandledRejection', onUnhandledRejection);
    }
});

test('R3-06 (P2-R2-01): async onToast rejection across plain toast message and toast RPC paths produces 0 unhandledRejection and reports safely', async () => {
    const unhandledRejections = [];
    const onUnhandledRejection = (reason) => {
        unhandledRejections.push(reason);
    };
    process.on('unhandledRejection', onUnhandledRejection);

    const prevWarn = console.warn;

    try {
        // 1. Direct dispatchHostToast MUST return the Promise produced by async onToast (never drop it)
        const expectedDirectErr = new Error('direct async onToast rejection');
        const directResult = dispatchHostToast(
            { level: 'info', message: 'direct-test' },
            async () => {
                await Promise.resolve();
                throw expectedDirectErr;
            },
        );
        assert.equal(typeof /** @type {any} */ (directResult)?.then, 'function', 'dispatchHostToast MUST return async onToast Promise');
        await assert.rejects(/** @type {Promise<unknown>} */ (directResult), (err) => err === expectedDirectErr);

        // 2. Mounted sandbox controller: BOTH plain `toast` MessagePort path AND `toast` RPC path
        //    with async rejecting onToast -> 0 unhandledRejection & captured by reportError!
        /** @type {Array<{ ctx: string; error: unknown }>} */
        const reportedErrors = [];
        /** @type {Array<{ level: string; message?: string }>} */
        const seenToasts = [];

        await withMockDomHost(async ({ container, completeHandshake }) => {
            const handle = mountTavernHelperSandbox({
                container,
                html: '<div></div>',
                headless: true,
                bridge: null,
                onToast: async (req) => {
                    seenToasts.push({ level: req.level, message: req.message });
                    await Promise.resolve();
                    throw new Error(`async toast failed: ${req.message}`);
                },
                reportError: (ctx, error) => {
                    reportedErrors.push({ ctx, error });
                },
            });

            try {
                const hostPortRef = completeHandshake(handle.iframe);
                await new Promise((r) => setTimeout(r, 15));
                assert.ok(hostPortRef && typeof hostPortRef.onmessage === 'function');

                // Path A: plain `toast` MessagePort message
                hostPortRef.onmessage({ data: { type: 'toast', level: 'error', message: 'plain-toast-msg' } });
                // Path B: `toast` RPC message
                hostPortRef.onmessage({ data: { type: 'rpc', id: 701, method: 'toast', params: { level: 'warning', message: 'rpc-toast-msg' } } });
                await new Promise((r) => setTimeout(r, 30));

                assert.deepEqual(seenToasts, [
                    { level: 'error', message: 'plain-toast-msg' },
                    { level: 'warning', message: 'rpc-toast-msg' },
                ]);
                assert.equal(reportedErrors.length, 2, 'both plain toast and RPC toast async rejections must be reported');
                assert.equal(reportedErrors[0].ctx, 'onToast');
                assert.match(String(/** @type {Error} */ (reportedErrors[0].error).message), /plain-toast-msg/);
                assert.equal(reportedErrors[1].ctx, 'onToast');
                assert.match(String(/** @type {Error} */ (reportedErrors[1].error).message), /rpc-toast-msg/);
                assert.ok(hostPortRef.sent.some((r) => r.type === 'rpc_res' && r.id === 701 && r.ok === true), 'toast RPC settles cleanly');
            } finally {
                handle.dispose();
            }
        });

        // 3. Direct createSandboxRpcDispatcher `toast` RPC branch using default safeReportSandboxError (console.warn)
        const warnLogs = [];
        console.warn = (...args) => { warnLogs.push(args); };
        const dispatch = createSandboxRpcDispatcher({
            bridge: null,
            activeFloorGenerations: new Set(),
            activeAudioClips: new Map(),
            getHostPort: () => null,
            isDisposed: () => false,
            withSuppressedEcho: (fn) => fn(),
            pushContextSnapshot: async () => {},
            onToast: async (req) => {
                await Promise.resolve();
                throw new Error(`direct-rpc-toast-reject: ${req.message}`);
            },
        });
        const rpcRes = await dispatch('toast', { level: 'info', message: 'direct-rpc' });
        assert.deepEqual(rpcRes, { ok: true });

        // Drain macrotask queue so Node emits any leaked unhandledRejection before asserting
        await new Promise((r) => setTimeout(r, 40));
        assert.equal(warnLogs.length, 1, 'default reportError (safeReportSandboxError) must capture async toast RPC rejection');
        assert.match(String(warnLogs[0][0]), /\(onToast\)/);
        assert.match(String(warnLogs[0][1]?.message), /direct-rpc-toast-reject: direct-rpc/);
        assert.deepEqual(unhandledRejections, [], 'MUST have 0 unhandledRejection across plain toast and toast RPC async failures');
    } finally {
        console.warn = prevWarn;
        process.off('unhandledRejection', onUnhandledRejection);
    }
});

test('only explicit trusted mounts use same-origin srcdoc in Tauri and clean up via host registry before removal', async () => {
    await withMockDomHost(async ({ container }) => {
        window.isTauri = true;
        window.location = { origin: 'https://tauri.localhost' };
        const options = { container, html: '<div>card</div>', sandboxAttr: TAVERN_TRUSTED_SANDBOX_ATTR };
        assert.throws(() => mountTavernHelperSandbox(options), /allow-same-origin/);
        const handle = mountTavernHelperSandbox({ ...options, trustTier: 'trusted' });
        const frame = handle.iframe;
        assert.ok(frame.srcdoc.includes('<base href="https://tauri.localhost/">'));
        const cfgMatch = /const CFG = (\{[\s\S]*?\});\n/.exec(frame.srcdoc);
        assert.ok(cfgMatch);
        const cfg = JSON.parse(cfgMatch[1]);
        const registrar = window.__ttClaimTrustedFrameCleanup(cfg.nonce);
        assert.ok(registrar, 'host cleanup registrar must be claimable once by session nonce');
        assert.equal(window.__ttClaimTrustedFrameCleanup(cfg.nonce), null, 'nonce claim must be single-use');
        const calls = [];
        registrar.setUnloadNotifier(() => calls.push('pagehide'));
        registrar.register(() => calls.push('cleanup'));
        frame.remove = () => calls.push(frame.src);
        handle.dispose();
        handle.dispose();
        assert.deepEqual(calls, ['pagehide', 'cleanup', 'about:blank']);
    });
});

test('Phase B2: tt-sandbox protocol mounts via convertFileSrc, revokes on early dispose race, revokes on normal dispose, and falls back to srcdoc when unavailable', async () => {
    // 1. Normal tt-sandbox mount -> iframe.src = tt-sandbox URL (srcdoc stays empty) -> dispose() clears src & revokes token once.
    await withMockDomHost(async ({ container }) => {
        const registered = [];
        const revoked = [];
        const removedAttrs = [];
        globalThis.window.isTauri = true;
        globalThis.window.__TAURI_INTERNALS__ = {
            invoke: async (command, args) => {
                if (command === 'register_sandbox_document') {
                    registered.push(args.html);
                    return 'sandbox-token-001';
                }
                if (command === 'revoke_sandbox_document') {
                    revoked.push(args.token);
                    return null;
                }
                throw new Error(`Unexpected command: ${command}`);
            },
            convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
        };

        const handle = mountTavernHelperSandbox({
            container,
            html: '<div id="hello">tt-sandbox</div>',
            headless: false,
            bridge: null,
        });
        const origRemoveAttribute = handle.iframe.removeAttribute.bind(handle.iframe);
        handle.iframe.removeAttribute = (name) => {
            removedAttrs.push(name);
            return origRemoveAttribute(name);
        };

        await new Promise((r) => setTimeout(r, 15));
        assert.equal(registered.length, 1);
        assert.ok(registered[0].includes('tt-sandbox'));
        assert.equal(handle.iframe.src, 'tt-sandbox://localhost/sandbox-token-001');
        assert.equal(handle.iframe.srcdoc, '');

        handle.dispose();
        await new Promise((r) => setTimeout(r, 15));
        assert.equal(handle.iframe.src, 'about:blank');
        assert.ok(removedAttrs.includes('src'));
        assert.ok(removedAttrs.includes('srcdoc'));
        assert.deepEqual(revoked, ['sandbox-token-001']);

        // Idempotent second dispose does not double-revoke
        handle.dispose();
        await new Promise((r) => setTimeout(r, 10));
        assert.deepEqual(revoked, ['sandbox-token-001']);
    });

    // 2. Early dispose BEFORE register_sandbox_document resolves -> NEVER assigns iframe.src and immediately revokes token!
    await withMockDomHost(async ({ container }) => {
        const gate = Promise.withResolvers();
        const revoked = [];
        globalThis.window.isTauri = true;
        globalThis.window.__TAURI_INTERNALS__ = {
            invoke: async (command, args) => {
                if (command === 'register_sandbox_document') {
                    return gate.promise;
                }
                if (command === 'revoke_sandbox_document') {
                    revoked.push(args.token);
                    return null;
                }
                throw new Error(`Unexpected command: ${command}`);
            },
            convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
        };

        const handle = mountTavernHelperSandbox({
            container,
            html: '<div>early-dispose</div>',
            headless: true,
            bridge: null,
        });
        handle.dispose();
        gate.resolve('sandbox-token-early');
        await new Promise((r) => setTimeout(r, 15));

        assert.equal(handle.iframe.src, undefined, 'early-disposed iframe must NEVER receive iframe.src');
        assert.deepEqual(revoked, ['sandbox-token-early'], 'early-disposed token must be revoked immediately on resolve');
    });

    // 3. Non-Tauri environment (window.isTauri !== true) assigns iframe.srcdoc directly
    await withMockDomHost(async ({ container }) => {
        const handle = mountTavernHelperSandbox({
            container,
            html: '<div id="non-tauri-doc">non-tauri</div>',
            headless: true,
            bridge: null,
        });
        assert.equal(handle.iframe.src, undefined);
        assert.ok(handle.iframe.srcdoc.includes('non-tauri-doc'));
        assert.equal(handle.getLifecycleState(), 'mounting');
        handle.dispose();
        assert.equal(handle.getLifecycleState(), 'disposed');
    });
});

test('Phase B R1 (P1-01): real Tauri mode fails closed on register_sandbox_document / convertFileSrc errors without EVER assigning iframe.srcdoc', async () => {
    const unhandledRejections = [];
    const onUnhandled = (reason) => unhandledRejections.push(reason);
    process.on('unhandledRejection', onUnhandled);

    const runFailureCase = async ({ label, internalsOverride, invokeImpl, convertFileSrcImpl, throwOnSrcSet = false, expectedRevoked = [] }) => {
        await withMockDomHost(async ({ container }) => {
            const revoked = [];
            const violations = [];
            const mountFailures = [];
            const reported = [];
            let srcdocAssignments = 0;

            const origCreateElement = globalThis.document.createElement.bind(globalThis.document);
            globalThis.document.createElement = (...args) => {
                const frame = origCreateElement(...args);
                let srcdocVal = '';
                Object.defineProperty(frame, 'srcdoc', {
                    configurable: true,
                    enumerable: true,
                    get: () => srcdocVal,
                    set: (v) => {
                        srcdocAssignments += 1;
                        srcdocVal = v;
                    },
                });
                if (throwOnSrcSet) {
                    Object.defineProperty(frame, 'src', {
                        configurable: true,
                        enumerable: true,
                        get: () => undefined,
                        set: () => {
                            throw new Error('iframe.src assignment rejected');
                        },
                    });
                }
                return frame;
            };

            globalThis.window.isTauri = true;
            if (internalsOverride !== undefined) {
                globalThis.window.__TAURI_INTERNALS__ = internalsOverride;
            } else {
                globalThis.window.__TAURI_INTERNALS__ = {
                    invoke: (command, args) => {
                        if (command === 'revoke_sandbox_document') {
                            revoked.push(args.token);
                            return Promise.resolve(null);
                        }
                        return invokeImpl(command, args);
                    },
                    convertFileSrc: convertFileSrcImpl ?? ((filePath, protocol) => `${protocol}://localhost/${filePath}`),
                };
            }

            const handle = mountTavernHelperSandbox({
                container,
                html: `<div id="fail-case">${label}</div>`,
                headless: true,
                bridge: null,
                handshakeTimeoutMs: 5000,
                onViolation: (v) => violations.push(v),
                onMountFailed: (err) => mountFailures.push(err),
                reportError: (ctx, err) => reported.push({ ctx, err }),
            });

            await new Promise((r) => setTimeout(r, 20));
            assert.equal(srcdocAssignments, 0, `${label}: iframe.srcdoc MUST NEVER be assigned in real Tauri mode`);
            assert.equal(handle.iframe.srcdoc, '', `${label}: iframe.srcdoc must remain empty`);
            assert.equal(handle.iframe.src, undefined, `${label}: iframe.src must remain unassigned`);
            assert.equal(handle.getLifecycleState(), 'failed', `${label}: lifecycleState must transition to failed`);
            assert.equal(mountFailures.length, 1, `${label}: onMountFailed must be called once`);
            assert.ok(
                violations.some((v) => v.code === 'TAVERN_HELPER_SANDBOX_MOUNT_FAILED'),
                `${label}: TAVERN_HELPER_SANDBOX_MOUNT_FAILED violation must surface`,
            );
            assert.ok(reported.length >= 1, `${label}: reportError must capture the failure`);
            assert.deepEqual(revoked, expectedRevoked, `${label}: obtained token must be revoked on downstream failure`);

            handle.dispose();
            assert.equal(srcdocAssignments, 0, `${label}: dispose must still never assign iframe.srcdoc`);
        });
    };

    try {
        await runFailureCase({
            label: 'async-reject',
            invokeImpl: async () => { throw new Error('register IPC rejected'); },
        });
        await runFailureCase({
            label: 'sync-throw',
            invokeImpl: () => { throw new Error('register IPC sync throw'); },
        });
        await runFailureCase({
            label: 'empty-token',
            invokeImpl: async () => '',
        });
        await runFailureCase({
            label: 'null-token',
            invokeImpl: async () => null,
        });
        await runFailureCase({
            label: 'convertFileSrc-throw',
            invokeImpl: async () => 'tok-convert-throw',
            convertFileSrcImpl: () => { throw new Error('convertFileSrc boom'); },
            expectedRevoked: ['tok-convert-throw'],
        });
        await runFailureCase({
            label: 'convertFileSrc-empty-url',
            invokeImpl: async () => 'tok-empty-url',
            convertFileSrcImpl: () => '   ',
            expectedRevoked: ['tok-empty-url'],
        });
        await runFailureCase({
            label: 'missing-tauri-internals',
            internalsOverride: null,
        });
        await runFailureCase({
            label: 'missing-invoke-capability',
            internalsOverride: {
                convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
            },
        });
        await runFailureCase({
            label: 'missing-convertFileSrc-capability',
            internalsOverride: {
                invoke: async () => 'tok-unused',
            },
        });
        await runFailureCase({
            label: 'iframe-src-setter-throw',
            invokeImpl: async () => 'tok-src-setter-throw',
            throwOnSrcSet: true,
            expectedRevoked: ['tok-src-setter-throw'],
        });

        await new Promise((r) => setTimeout(r, 20));
        assert.deepEqual(unhandledRejections, []);
    } finally {
        process.off('unhandledRejection', onUnhandled);
    }
});

test('Phase B R1 (P1-02 + P2-05): lifecycle state machine handles handshake timeout, port-transfer failure, and post-handshake document release', async () => {
    // 1. Handshake timeout transitions mounting -> failed, removes message listener, revokes token, and invokes onMountFailed
    await withMockDomHost(async ({ container, winListeners }) => {
        const revoked = [];
        const violations = [];
        const mountFailures = [];
        let registeredHtml = '';

        globalThis.window.isTauri = true;
        globalThis.window.__TAURI_INTERNALS__ = {
            invoke: async (command, args) => {
                if (command === 'register_sandbox_document') {
                    registeredHtml = args.html;
                    return 'tok-timeout-001';
                }
                if (command === 'revoke_sandbox_document') {
                    revoked.push(args.token);
                    return null;
                }
                throw new Error(`Unexpected command: ${command}`);
            },
            convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
        };

        const handle = mountTavernHelperSandbox({
            container,
            html: '<div>timeout-case</div>',
            headless: true,
            bridge: null,
            handshakeTimeoutMs: 25,
            onViolation: (v) => violations.push(v),
            onMountFailed: (err) => mountFailures.push(err),
            reportError: () => {},
        });

        assert.equal(handle.getLifecycleState(), 'mounting');
        await new Promise((r) => setTimeout(r, 10));
        assert.equal(handle.getLifecycleState(), 'mounting');
        assert.equal(revoked.length, 0);

        // Wait past handshake timeout
        await new Promise((r) => setTimeout(r, 40));
        assert.equal(handle.getLifecycleState(), 'failed');
        assert.equal(mountFailures.length, 1);
        assert.match(mountFailures[0].message, /timed out/i);
        assert.ok(violations.some((v) => v.code === 'TAVERN_HELPER_SANDBOX_MOUNT_FAILED' && v.operation === 'handshakeTimeout'));
        assert.deepEqual(revoked, ['tok-timeout-001']);
        assert.equal((winListeners.get('message') || []).length, 0, 'window message listener must be removed on timeout');

        // Late ready packet MUST NOT transition failed handle back to ready
        const nonceMatch = /"nonce":"([^"]+)"/.exec(registeredHtml);
        assert.ok(nonceMatch);
        for (const fn of (winListeners.get('message') || []).slice()) {
            fn({ source: handle.iframe.contentWindow, data: { type: 'tt-th:ready', nonce: nonceMatch[1] } });
        }
        assert.equal(handle.getLifecycleState(), 'failed');
        handle.dispose();
        assert.equal(handle.getLifecycleState(), 'disposed');
    });

    // 2. Port-transfer postMessage throw closes hostPort, transitions to failed, revokes token, and invokes onMountFailed
    {
        let port1Closed = 0;
        let port2Closed = 0;
        await withMockDomHost(
            async ({ container, winListeners }) => {
                const revoked = [];
                const violations = [];
                const mountFailures = [];
                let registeredHtml = '';

                globalThis.window.isTauri = true;
                globalThis.window.__TAURI_INTERNALS__ = {
                    invoke: async (command, args) => {
                        if (command === 'register_sandbox_document') {
                            registeredHtml = args.html;
                            return 'tok-port-fail-001';
                        }
                        if (command === 'revoke_sandbox_document') {
                            revoked.push(args.token);
                            return null;
                        }
                        throw new Error(`Unexpected command: ${command}`);
                    },
                    convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
                };

                const handle = mountTavernHelperSandbox({
                    container,
                    html: '<div>port-fail</div>',
                    headless: true,
                    bridge: null,
                    handshakeTimeoutMs: 5000,
                    onViolation: (v) => violations.push(v),
                    onMountFailed: (err) => mountFailures.push(err),
                    reportError: () => {},
                });

                await new Promise((r) => setTimeout(r, 15));
                const nonceMatch = /"nonce":"([^"]+)"/.exec(registeredHtml);
                assert.ok(nonceMatch, 'registered HTML must contain nonce');
                for (const fn of (winListeners.get('message') || []).slice()) {
                    fn({ source: handle.iframe.contentWindow, data: { type: 'tt-th:ready', nonce: nonceMatch[1] } });
                }
                await new Promise((r) => setTimeout(r, 15));

                assert.equal(port1Closed, 1, 'hostPort (port1) must be closed on port transfer failure');
                assert.equal(port2Closed, 1, 'port2 must be closed on port transfer failure');
                assert.equal(handle.getLifecycleState(), 'failed');
                assert.equal(mountFailures.length, 1);
                assert.match(mountFailures[0].message, /port transfer boom/);
                assert.ok(violations.some((v) => v.code === 'TAVERN_HELPER_SANDBOX_MOUNT_FAILED' && v.operation === 'handshakePortTransfer'));
                assert.deepEqual(revoked, ['tok-port-fail-001']);

                handle.dispose();
                assert.equal(port1Closed, 1, 'closed hostPort must not be closed twice on dispose');
            },
            {
                onIframePostMessage() {
                    throw new Error('port transfer boom');
                },
                createPortPair() {
                    return {
                        port1: { onmessage: null, start() {}, close() { port1Closed += 1; }, postMessage() {} },
                        port2: { onmessage: null, start() {}, close() { port2Closed += 1; }, postMessage() {} },
                    };
                },
            },
        );
    }

    // 3. Successful handshake transitions to ready and IMMEDIATELY releases/revokes registered document token once
    await withMockDomHost(async ({ container, winListeners }) => {
        const revoked = [];
        let registeredHtml = '';

        globalThis.window.isTauri = true;
        globalThis.window.__TAURI_INTERNALS__ = {
            invoke: async (command, args) => {
                if (command === 'register_sandbox_document') {
                    registeredHtml = args.html;
                    return 'tok-ready-release-001';
                }
                if (command === 'revoke_sandbox_document') {
                    revoked.push(args.token);
                    return null;
                }
                throw new Error(`Unexpected command: ${command}`);
            },
            convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
        };

        const handle = mountTavernHelperSandbox({
            container,
            html: '<div>ready-release</div>',
            headless: true,
            bridge: null,
            handshakeTimeoutMs: 5000,
            reportError: () => {},
        });

        await new Promise((r) => setTimeout(r, 15));
        assert.equal(handle.getLifecycleState(), 'mounting');
        assert.deepEqual(revoked, []);

        const nonceMatch = /"nonce":"([^"]+)"/.exec(registeredHtml);
        assert.ok(nonceMatch);
        for (const fn of (winListeners.get('message') || []).slice()) {
            fn({ source: handle.iframe.contentWindow, data: { type: 'tt-th:ready', nonce: nonceMatch[1] } });
        }
        await new Promise((r) => setTimeout(r, 15));

        assert.equal(handle.getLifecycleState(), 'ready');
        assert.deepEqual(revoked, ['tok-ready-release-001'], 'token must be released immediately after handshake succeeds');

        // Disposing afterward cleans up iframe.src but MUST NOT double-revoke the already-released token
        handle.dispose();
        await new Promise((r) => setTimeout(r, 15));
        assert.equal(handle.getLifecycleState(), 'disposed');
        assert.equal(handle.iframe.src, 'about:blank');
        assert.deepEqual(revoked, ['tok-ready-release-001']);
    });
});

test('Phase B R1 (P2-01): failed async revoke_sandbox_document retries ONLY revoke IPC on subsequent dispose() without repeating DOM/port/listener cleanup', async () => {
    const unhandledRejections = [];
    const onUnhandled = (reason) => unhandledRejections.push(reason);
    process.on('unhandledRejection', onUnhandled);

    try {
        let portCloseCalls = 0;
        await withMockDomHost(
            async ({ container, winListeners }) => {
                let failRevoke = true;
                let revokeAttempts = 0;
                let unsubBridgeCalls = 0;
                let unsubMirrorCalls = 0;
                let iframeRemoveCalls = 0;
                let registeredHtml = '';
                const reported = [];

                globalThis.window.isTauri = true;
                globalThis.window.__TAURI_INTERNALS__ = {
                    invoke: async (command, args) => {
                        if (command === 'register_sandbox_document') {
                            registeredHtml = args.html;
                            return 'tok-retry-revoke';
                        }
                        if (command === 'revoke_sandbox_document') {
                            revokeAttempts += 1;
                            if (failRevoke) {
                                throw new Error(`revoke attempt #${revokeAttempts} failed`);
                            }
                            return null;
                        }
                        throw new Error(`Unexpected command: ${command}`);
                    },
                    convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
                };

                const bridge = /** @type {any} */ ({
                    subscribeEvents: () => () => { unsubBridgeCalls += 1; },
                    onMirrorSync: () => () => { unsubMirrorCalls += 1; },
                });

                const handle = mountTavernHelperSandbox({
                    container,
                    html: '<div>retry-revoke</div>',
                    headless: true,
                    bridge,
                    handshakeTimeoutMs: 5000,
                    reportError: (ctx, err) => reported.push({ ctx, err }),
                });

                const origRemove = handle.iframe.remove.bind(handle.iframe);
                handle.iframe.remove = () => {
                    iframeRemoveCalls += 1;
                    return origRemove();
                };

                await new Promise((r) => setTimeout(r, 15));
                // Complete handshake so port is established AND post-handshake revoke fails on attempt #1!
                const nonceMatch = /"nonce":"([^"]+)"/.exec(registeredHtml);
                assert.ok(nonceMatch);
                for (const fn of (winListeners.get('message') || []).slice()) {
                    fn({ source: handle.iframe.contentWindow, data: { type: 'tt-th:ready', nonce: nonceMatch[1] } });
                }
                await new Promise((r) => setTimeout(r, 15));
                assert.equal(handle.getLifecycleState(), 'ready');
                assert.equal(revokeAttempts, 1, 'post-handshake revoke should attempt once and fail');

                // Dispose #1: teardown runs once AND retries revoke (still failing on attempt #2)
                handle.dispose();
                await new Promise((r) => setTimeout(r, 15));
                assert.equal(revokeAttempts, 2);
                assert.equal(iframeRemoveCalls, 1);
                assert.equal(portCloseCalls, 1);
                assert.equal(unsubBridgeCalls, 1);
                assert.equal(unsubMirrorCalls, 1);

                // Dispose #2 after IPC recovers: retries ONLY revoke_sandbox_document (attempt #3 succeeds)
                failRevoke = false;
                handle.dispose();
                await new Promise((r) => setTimeout(r, 15));
                assert.equal(revokeAttempts, 3);
                assert.equal(iframeRemoveCalls, 1, 'iframe.remove must NOT re-run on revoke retry');
                assert.equal(portCloseCalls, 1, 'port.close must NOT re-run on revoke retry');
                assert.equal(unsubBridgeCalls, 1, 'unsubBridge must NOT re-run on revoke retry');
                assert.equal(unsubMirrorCalls, 1, 'unsubMirror must NOT re-run on revoke retry');

                // Dispose #3 after revoke succeeded: complete no-op (MUST NOT revoke again!)
                handle.dispose();
                await new Promise((r) => setTimeout(r, 15));
                assert.equal(revokeAttempts, 3, 'succeeded revoke must NOT be retried again');
                assert.equal(reported.filter((r) => r.ctx === 'revokeSandboxDocument').length, 2);
            },
            {
                createPortPair() {
                    return {
                        port1: { onmessage: null, start() {}, close() { portCloseCalls += 1; }, postMessage() {} },
                        port2: { onmessage: null, start() {}, close() {}, postMessage() {} },
                    };
                },
            },
        );

        // Late registration resolving AFTER dispose() whose first revoke throws synchronously retries ONLY revoke on next dispose()
        await withMockDomHost(async ({ container }) => {
            const gate = Promise.withResolvers();
            let failLateRevoke = true;
            let lateRevokeAttempts = 0;
            let iframeRemoveCalls = 0;

            globalThis.window.isTauri = true;
            globalThis.window.__TAURI_INTERNALS__ = {
                invoke: (command) => {
                    if (command === 'register_sandbox_document') return gate.promise;
                    if (command === 'revoke_sandbox_document') {
                        lateRevokeAttempts += 1;
                        if (failLateRevoke) throw new Error('sync revoke throw');
                        return Promise.resolve(null);
                    }
                    throw new Error(`Unexpected command: ${command}`);
                },
                convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
            };

            const handle = mountTavernHelperSandbox({
                container,
                html: '<div>late-revoke-retry</div>',
                headless: true,
                bridge: null,
                reportError: () => {},
            });
            const origRemove = handle.iframe.remove.bind(handle.iframe);
            handle.iframe.remove = () => { iframeRemoveCalls += 1; return origRemove(); };

            handle.dispose();
            assert.equal(iframeRemoveCalls, 1);

            gate.resolve('tok-late-retry');
            await new Promise((r) => setTimeout(r, 15));
            assert.equal(lateRevokeAttempts, 1);
            assert.equal(handle.iframe.src, undefined);

            failLateRevoke = false;
            handle.dispose();
            await new Promise((r) => setTimeout(r, 15));
            assert.equal(lateRevokeAttempts, 2, 'subsequent dispose() must retry failed late revoke');
            assert.equal(iframeRemoveCalls, 1, 'iframe.remove must NOT repeat on late revoke retry');

            handle.dispose();
            await new Promise((r) => setTimeout(r, 15));
            assert.equal(lateRevokeAttempts, 2, 'succeeded late revoke must NOT repeat');
        });

        await new Promise((r) => setTimeout(r, 20));
        assert.deepEqual(unhandledRejections, []);
    } finally {
        process.off('unhandledRejection', onUnhandled);
    }
});

test('Phase B R2 (P1-02): ordinary floor preview WITHOUT onMountFailed immediately cleans up host subscriptions and iframe on failure while keeping violation banner until dispose', async () => {
    for (const mode of ['handshake-timeout', 'port-transfer-throw']) {
        let portCloseCalls = 0;
        let port2CloseCalls = 0;
        await withMockDomHost(
            async ({ container, winListeners }) => {
                let unsubBridgeCalls = 0;
                let unsubMirrorCalls = 0;
                let iframeRemoveCalls = 0;
                let bannerRemoveCalls = 0;
                let removeWinListenerCalls = 0;
                const revoked = [];
                let registeredHtml = '';

                const origRemoveWinListener = globalThis.window.removeEventListener.bind(globalThis.window);
                globalThis.window.removeEventListener = (type, fn) => {
                    removeWinListenerCalls += 1;
                    return origRemoveWinListener(type, fn);
                };

                const origCreateElement = globalThis.document.createElement.bind(globalThis.document);
                globalThis.document.createElement = (tag) => {
                    const el = origCreateElement(tag);
                    if (tag === 'iframe') {
                        const origRemove = el.remove.bind(el);
                        el.remove = () => {
                            iframeRemoveCalls += 1;
                            return origRemove();
                        };
                        if (mode === 'port-transfer-throw') {
                            el.contentWindow = {
                                postMessage() {
                                    throw new Error('port transfer failed');
                                },
                            };
                        }
                    } else if (tag === 'div') {
                        el.remove = () => { bannerRemoveCalls += 1; };
                    }
                    return el;
                };

                const prepended = [];
                container.prepend = (node) => { prepended.push(node); };

                globalThis.window.isTauri = true;
                globalThis.window.__TAURI_INTERNALS__ = {
                    invoke: async (command, args) => {
                        if (command === 'register_sandbox_document') {
                            registeredHtml = args.html;
                            return `tok-floor-${mode}`;
                        }
                        if (command === 'revoke_sandbox_document') {
                            revoked.push(args.token);
                            return null;
                        }
                        throw new Error(`Unexpected command: ${command}`);
                    },
                    convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
                };

                // Intentionally omit `onMountFailed` (same contract as `html-code-preview.js`)
                const handle = mountTavernHelperSandbox({
                    container,
                    html: `<div id="floor-card">${mode}</div>`,
                    headless: false,
                    handshakeTimeoutMs: mode === 'handshake-timeout' ? 25 : 5000,
                    bridge: /** @type {any} */ ({
                        subscribeEvents: () => () => { unsubBridgeCalls += 1; },
                        onMirrorSync: () => () => { unsubMirrorCalls += 1; },
                    }),
                    reportError: () => {},
                });

                await new Promise((r) => setTimeout(r, 15));
                if (mode === 'port-transfer-throw') {
                    const nonceMatch = /"nonce":"([^"]+)"/.exec(registeredHtml);
                    assert.ok(nonceMatch);
                    for (const fn of (winListeners.get('message') || []).slice()) {
                        fn({ source: handle.iframe.contentWindow, data: { type: 'tt-th:ready', nonce: nonceMatch[1] } });
                    }
                    await new Promise((r) => setTimeout(r, 15));
                } else {
                    await new Promise((r) => setTimeout(r, 45));
                }

                // BEFORE dispose() is ever called, failed ordinary floor MUST already release subscriptions, listener, port & iframe!
                assert.equal(handle.getLifecycleState(), 'failed', `${mode}: state must be failed`);
                assert.equal(unsubBridgeCalls, 1, `${mode}: subscribeEvents must unsubscribe immediately on mount failure`);
                assert.equal(unsubMirrorCalls, 1, `${mode}: onMirrorSync must unsubscribe immediately on mount failure`);
                assert.equal(iframeRemoveCalls, 1, `${mode}: failed iframe must be removed immediately`);
                assert.equal(removeWinListenerCalls, 1, `${mode}: window message listener must be removed strictly once`);
                assert.deepEqual(revoked, [`tok-floor-${mode}`], `${mode}: sandbox token must be revoked on failure`);
                assert.equal(prepended.length, 1, `${mode}: violation banner must stay rendered on non-headless floor card`);
                assert.equal(bannerRemoveCalls, 0, `${mode}: violation banner remains visible until outer dispose()`);
                if (mode === 'port-transfer-throw') {
                    assert.equal(portCloseCalls, 1);
                    assert.equal(port2CloseCalls, 1);
                }

                // Calling dispose() later transitions failed -> disposed, removes banner once, and does NOT duplicate any cleanup!
                handle.dispose();
                assert.equal(handle.getLifecycleState(), 'disposed', `${mode}: dispose() must transition failed -> disposed`);
                assert.equal(bannerRemoveCalls, 1, `${mode}: dispose() removes violation banner once`);
                assert.equal(unsubBridgeCalls, 1, `${mode}: dispose() must NOT duplicate unsubBridge`);
                assert.equal(unsubMirrorCalls, 1, `${mode}: dispose() must NOT duplicate unsubMirror`);
                assert.equal(iframeRemoveCalls, 1, `${mode}: dispose() must NOT duplicate iframe.remove`);
                assert.equal(removeWinListenerCalls, 1, `${mode}: dispose() must NOT duplicate removeEventListener`);

                // Calling dispose() a second time is strictly idempotent
                handle.dispose();
                assert.equal(bannerRemoveCalls, 1);
                assert.equal(unsubBridgeCalls, 1);
                assert.equal(unsubMirrorCalls, 1);
                assert.equal(iframeRemoveCalls, 1);
                assert.equal(removeWinListenerCalls, 1);
            },
            {
                createPortPair() {
                    return {
                        port1: { onmessage: null, start() {}, close() { portCloseCalls += 1; }, postMessage() {} },
                        port2: { onmessage: null, start() {}, close() { port2CloseCalls += 1; }, postMessage() {} },
                    };
                },
            },
        );
    }

    // P1-02-R1: when port-transfer throws AND hostPort.close() fails on attempt 1, reference is retained so dispose() retries ONLY port close until recovery
    {
        let failPort1Close = true;
        let port1CloseCalls = 0;
        let port2CloseCalls = 0;
        let port1PostCalls = 0;
        const portCloseError = new Error('hostPort.close transient boom');

        await withMockDomHost(
            async ({ container, winListeners }) => {
                let unsubBridgeCalls = 0;
                let unsubMirrorCalls = 0;
                let iframeRemoveCalls = 0;
                let bannerRemoveCalls = 0;
                let registeredHtml = '';

                const origCreateElement = globalThis.document.createElement.bind(globalThis.document);
                globalThis.document.createElement = (tag) => {
                    const el = origCreateElement(tag);
                    if (tag === 'iframe') {
                        const origRemove = el.remove.bind(el);
                        el.remove = () => { iframeRemoveCalls += 1; return origRemove(); };
                        el.contentWindow = {
                            postMessage() { throw new Error('port transfer failed'); },
                        };
                    } else if (tag === 'div') {
                        el.remove = () => { bannerRemoveCalls += 1; };
                    }
                    return el;
                };
                container.prepend = () => {};

                globalThis.window.isTauri = true;
                globalThis.window.__TAURI_INTERNALS__ = {
                    invoke: async (command, args) => {
                        if (command === 'register_sandbox_document') {
                            registeredHtml = args.html;
                            return 'tok-port-close-retry';
                        }
                        if (command === 'revoke_sandbox_document') return null;
                        throw new Error(`Unexpected command: ${command}`);
                    },
                    convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
                };

                const handle = mountTavernHelperSandbox({
                    container,
                    html: '<div id="port-close-retry">retry</div>',
                    headless: false,
                    bridge: /** @type {any} */ ({
                        subscribeEvents: () => () => { unsubBridgeCalls += 1; },
                        onMirrorSync: () => () => { unsubMirrorCalls += 1; },
                    }),
                    reportError: () => {},
                });

                await new Promise((r) => setTimeout(r, 15));
                const nonceMatch = /"nonce":"([^"]+)"/.exec(registeredHtml);
                assert.ok(nonceMatch);
                for (const fn of (winListeners.get('message') || []).slice()) {
                    fn({ source: handle.iframe.contentWindow, data: { type: 'tt-th:ready', nonce: nonceMatch[1] } });
                }
                await new Promise((r) => setTimeout(r, 15));

                // Attempt 1 (during fail cleanup): port1.close threw & stayed retained, port2.close succeeded once, other cleanup ran once
                assert.equal(handle.getLifecycleState(), 'failed');
                assert.equal(port1CloseCalls, 1);
                assert.equal(port2CloseCalls, 1);
                assert.equal(unsubBridgeCalls, 1);
                assert.equal(unsubMirrorCalls, 1);
                assert.equal(iframeRemoveCalls, 1);
                assert.equal(bannerRemoveCalls, 0);

                // Even while port1 is unclosed awaiting retry, failed handle MUST NOT post messages over it
                handle.emitEvent('ping', [1]);
                handle.updateThemeVars({ '--x': '1' });
                assert.equal(port1PostCalls, 0, 'failed handle must NEVER post to unclosed port');

                // Attempt 2 (dispose while port1.close STILL throws): throws portCloseError, removes banner once, does NOT duplicate port2 or other cleanup!
                assert.throws(() => handle.dispose(), (err) => err === portCloseError);
                assert.equal(handle.getLifecycleState(), 'disposed');
                assert.equal(port1CloseCalls, 2);
                assert.equal(port2CloseCalls, 1, 'already-closed port2 must NOT be closed again');
                assert.equal(bannerRemoveCalls, 1);
                assert.equal(unsubBridgeCalls, 1);
                assert.equal(unsubMirrorCalls, 1);
                assert.equal(iframeRemoveCalls, 1);

                // Attempt 3 (port1.close recovers): dispose() succeeds cleanly & clears reference
                failPort1Close = false;
                handle.dispose();
                assert.equal(port1CloseCalls, 3);
                assert.equal(port2CloseCalls, 1);
                assert.equal(bannerRemoveCalls, 1);
                assert.equal(unsubBridgeCalls, 1);
                assert.equal(unsubMirrorCalls, 1);
                assert.equal(iframeRemoveCalls, 1);

                // Attempt 4 (strictly idempotent after full completion)
                handle.dispose();
                assert.equal(port1CloseCalls, 3);
            },
            {
                createPortPair() {
                    return {
                        port1: {
                            onmessage: null,
                            start() {},
                            postMessage() { port1PostCalls += 1; },
                            close() {
                                port1CloseCalls += 1;
                                if (failPort1Close) throw portCloseError;
                            },
                        },
                        port2: { onmessage: null, start() {}, close() { port2CloseCalls += 1; }, postMessage() {} },
                    };
                },
            },
        );
    }
});
