import test from 'node:test';
import assert from 'node:assert/strict';
import vm from 'node:vm';

import {
    IFRAME_EVENTS,
    TAVERN_EVENTS,
    TAVERN_HELPER_SANDBOX_ATTR,
    TAVERN_SCRIPT_SANDBOX_ATTR,
    buildScopeContext,
    dispatchHostToast,
    encodeScriptInstanceKey,
    resolveCanonicalScopeKey,
    sanitizeToastRequest,
    validateMirrorIdentityAndEpoch,
} from '../src/tauri/main/services/tavern-helper/protocol.js';
import { createMirrorValidationCore } from '../src/tauri/main/services/tavern-helper/mirror-validation.js';
import {
    buildOfflineImportMapTag,
    buildOfflineLibsSource,
} from '../src/tauri/main/services/tavern-helper/offline-libs.js';
import {
    buildTavernHelperPreludeSource,
    buildTavernHelperSrcdoc,
} from '../src/tauri/main/services/tavern-helper/sandbox-prelude.js';
import { createSandboxRpcDispatcher } from '../src/tauri/main/services/tavern-helper/sandbox-rpc-dispatch.js';
import { mountTavernHelperSandbox } from '../src/tauri/main/services/tavern-helper/sandbox-host-controller.js';
import { installTavernHelperApi } from '../src/tauri/main/api/tavern-helper.js';

const plain = (v) => structuredClone(v);
const jsonPlain = (v) => JSON.parse(JSON.stringify(v));

function createSandboxVm({ initialContext = {}, initialMirror = null, scopeContext = {}, rpcHandler = null, contextEpoch = 0 } = {}) {
    const nonce = 'test-nonce-1234';
    const hostMessages = [];
    const windowListeners = new Map();
    let sandboxPort = null;
    let hostPort = null;

    const createPortPair = () => {
        const p1 = {
            onmessage: null,
            start() {},
            postMessage(msg) {
                queueMicrotask(() => {
                    p2.onmessage?.({ data: structuredClone(msg) });
                });
            },
        };
        const p2 = {
            onmessage: null,
            start() {},
            postMessage(msg) {
                hostMessages.push(msg);
                if (msg.type === 'rpc' && typeof rpcHandler === 'function') {
                    Promise.resolve()
                        .then(() => rpcHandler(msg))
                        .then(
                            (result) => p1.postMessage({ type: 'rpc_res', id: msg.id, ok: true, result }),
                            (err) => p1.postMessage({
                                type: 'rpc_res',
                                id: msg.id,
                                ok: false,
                                error: err?.message || String(err),
                                errorName: err?.name || 'Error',
                                errorCode: err?.code || '',
                            }),
                        );
                }
            },
        };
        return [p1, p2];
    };

    const [p1, p2] = createPortPair();
    hostPort = p1;
    sandboxPort = p2;

    const sandboxGlobal = {
        console,
        setTimeout,
        clearTimeout,
        queueMicrotask,
        Promise,
        URL,
        TextEncoder,
        TextDecoder,
        Math,
        Date,
        JSON,
        Map,
        Set,
        WeakMap,
        Proxy,
        Reflect,
        Object,
        Array,
        Error,
        TypeError,
        RangeError,
        RegExp,
        Number,
        String,
        Boolean,
        Symbol,
        parseInt,
        parseFloat,
        isNaN,
        isFinite,
        encodeURIComponent,
        decodeURIComponent,
        parent: {
            postMessage(msg) {
                if (msg && msg.type === 'tt-th:ready' && msg.nonce === nonce) {
                    const handlers = windowListeners.get('message') || [];
                    for (const fn of handlers.slice()) {
                        fn({ data: { type: 'tt-th:port', nonce }, ports: [sandboxPort] });
                    }
                }
            },
        },
        addEventListener(type, fn) {
            const list = windowListeners.get(type) || [];
            list.push(fn);
            windowListeners.set(type, list);
        },
        removeEventListener(type, fn) {
            const list = windowListeners.get(type) || [];
            const idx = list.indexOf(fn);
            if (idx !== -1) list.splice(idx, 1);
        },
    };
    sandboxGlobal.window = sandboxGlobal;
    sandboxGlobal.globalThis = sandboxGlobal;

    const ctx = vm.createContext(sandboxGlobal);
    vm.runInContext(buildOfflineLibsSource(), ctx);
    vm.runInContext(
        buildTavernHelperPreludeSource({
            sessionNonce: nonce,
            initialContext,
            initialMirror,
            scopeContext,
            iframeName: 'floor-0-card',
            contextEpoch,
        }),
        ctx,
    );

    return { ctx, sandbox: sandboxGlobal, hostPort, hostMessages };
}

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

    const scriptRequests = invoked.slice(1).map((i) => i.request);
    assert.deepEqual(scriptRequests, [
        { action: 'delete_script', scope: 'character', ownerId: 'Hero', id: 'A' },
        { action: 'delete_script', scope: 'preset', ownerId: 'P1', id: 'B' },
        { action: 'approve_script', scope: 'character', ownerId: 'Hero', id: 'A', expectedSha256: 'deadbeef' },
        { action: 'revoke_script_approval', scope: 'character', ownerId: 'Hero', id: 'A' },
        { action: 'update_script_buttons', scope: 'character', ownerId: 'Hero', id: 'A', buttons: [{ name: 'Run', visible: true }] },
        { action: 'list_scope_scripts', scope: 'preset', ownerId: 'P1' },
        { action: 'replace_scope_scripts', scope: 'preset', ownerId: 'P1', scripts: [{ id: 's2' }] },
        { action: 'sanitize_preset_for_export', presetName: 'P1', preset: { prompt: 'hi' } },
    ]);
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
    const prevDoc = globalThis.document;
    const prevWin = globalThis.window;
    const prevMC = globalThis.MessageChannel;
    const winListeners = new Map();
    const postedToSandbox = [];
    let fakeIframe = null;
    try {
        globalThis.window = /** @type {any} */ ({
            addEventListener(type, fn) {
                const list = winListeners.get(type) || [];
                list.push(fn);
                winListeners.set(type, list);
            },
            removeEventListener(type, fn) {
                const list = winListeners.get(type) || [];
                const i = list.indexOf(fn);
                if (i !== -1) list.splice(i, 1);
            },
        });
        globalThis.document = /** @type {any} */ ({
            createElement() {
                const attrs = {};
                fakeIframe = {
                    style: {},
                    attrs,
                    srcdoc: '',
                    contentWindow: {
                        postMessage(msg) { postedToSandbox.push(msg); },
                    },
                    setAttribute(k, v) { attrs[k] = v; },
                    removeAttribute(k) { delete attrs[k]; },
                    remove() {},
                };
                return fakeIframe;
            },
        });
        globalThis.MessageChannel = /** @type {any} */ (class {
            constructor() {
                this.port1 = {
                    onmessage: null,
                    start() {},
                    close() {},
                    postMessage(msg) { postedToSandbox.push(msg); },
                };
                this.port2 = {};
            }
        });
        const container = /** @type {any} */ ({ append() {}, prepend() {} });
        const handle = mountTavernHelperSandbox({
            container,
            html: '<div></div>',
            context: { stableChatId: 'chat-a', characterId: 'Alice', presetName: 'P1' },
            bridge: null,
            headless: true,
        });
        const nonceMatch = /"nonce":"([^"]+)"/.exec(fakeIframe.srcdoc);
        assert.ok(nonceMatch);
        for (const fn of (winListeners.get('message') || []).slice()) {
            fn({ source: fakeIframe.contentWindow, data: { type: 'tt-th:ready', nonce: nonceMatch[1] } });
        }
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
    } finally {
        globalThis.document = prevDoc;
        globalThis.window = prevWin;
        globalThis.MessageChannel = prevMC;
    }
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

function withMockDomHost(run) {
    const prevDoc = globalThis.document;
    const prevWin = globalThis.window;
    const prevMC = globalThis.MessageChannel;
    const winListeners = new Map();
    const postedToSandbox = [];
    const hostPorts = [];
    const iframes = [];
    globalThis.window = /** @type {any} */ ({
        addEventListener(type, fn) {
            const list = winListeners.get(type) || [];
            list.push(fn);
            winListeners.set(type, list);
        },
        removeEventListener(type, fn) {
            const list = winListeners.get(type) || [];
            const i = list.indexOf(fn);
            if (i !== -1) list.splice(i, 1);
        },
    });
    globalThis.document = /** @type {any} */ ({
        createElement() {
            const attrs = {};
            const frame = {
                style: {}, attrs, srcdoc: '',
                contentWindow: { postMessage(msg) { postedToSandbox.push(msg); } },
                setAttribute(k, v) { attrs[k] = v; },
                removeAttribute(k) { delete attrs[k]; },
                remove() {},
            };
            iframes.push(frame);
            return frame;
        },
    });
    globalThis.MessageChannel = /** @type {any} */ (class {
        constructor() {
            const sent = [];
            this.port1 = {
                onmessage: null, start() {}, close() {},
                sent,
                postMessage(msg) { sent.push(msg); postedToSandbox.push(msg); },
            };
            this.port2 = {};
            hostPorts.push(this.port1);
        }
    });
    const completeHandshake = (iframe) => {
        const match = /"nonce":"([^"]+)"/.exec(iframe.srcdoc);
        assert.ok(match);
        for (const fn of (winListeners.get('message') || []).slice()) {
            fn({ source: iframe.contentWindow, data: { type: 'tt-th:ready', nonce: match[1] } });
        }
        return hostPorts[hostPorts.length - 1];
    };
    const container = /** @type {any} */ ({ append() {}, prepend() {} });
    return Promise.resolve()
        .then(() => run({ container, iframes, hostPorts, postedToSandbox, completeHandshake }))
        .finally(() => {
            globalThis.document = prevDoc;
            globalThis.window = prevWin;
            globalThis.MessageChannel = prevMC;
        });
}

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

    // Direct replaceScopeScripts forwarding
    await api.tavernHelper.replaceScopeScripts('character', 'Alice', sampleTrees, { preserveForeignDataExceptScriptId: 'script-b' });
    assert.equal(ipcRequests.at(-1)?.preserveForeignDataExceptScriptId, 'script-b');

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

test('P1-R5-04: pre-handshake syncMirror for Chat A is discarded on updateContext to Chat B so Chat B rev 1 snapshot applies cleanly', async () => {
    await withMockDomHost(async ({ container, completeHandshake }) => {
        const bridge = /** @type {any} */ ({
            getContextSnapshot: async (ctx) => ({
                revision: 1,
                chatId: ctx.stableChatId,
                chat: [{ mes: 'hello B' }],
                variables: { owner: 'chat-B' },
            }),
        });
        const handle = mountTavernHelperSandbox({
            container, html: '<div></div>',
            context: { stableChatId: 'chat-A', chatRef: { kind: 'character', characterId: 'Alice', fileName: 'a.jsonl' } },
            initialMirror: { revision: 1, chatKey: 'chat-A', chat: [{ mes: 'old A' }], variables: { chat: { owner: 'chat-A', leaked: true } } },
            bridge, headless: true,
        });

        // Pre-handshake: Chat A mirror arrives, THEN context switches to Chat B before handshake completes!
        handle.syncMirror({ revision: 1, chatKey: 'chat-A', chat: [{ mes: 'stale syncMirror A' }], variables: { chat: { owner: 'chat-A', leaked: true } } }, 1);
        handle.updateContext({ stableChatId: 'chat-B', chatRef: { kind: 'character', characterId: 'Bob', fileName: 'b.jsonl' } });

        const port = completeHandshake(handle.iframe);
        await new Promise((r) => setTimeout(r, 15));

        // Stale Chat A mirror_sync MUST NOT be sent to the iframe!
        assert.equal(port.sent.filter((m) => m.type === 'mirror_sync').length, 0, 'stale pre-handshake Chat A mirror_sync must be discarded');
        const ctxSync = port.sent.find((m) => m.type === 'context_sync');
        assert.ok(ctxSync && ctxSync.reset === true, 'Chat B context_sync must arrive with reset: true');

        // Replay exact host messages into a real Prelude VM initially booted with Chat A (rev 1)
        const { sandbox: vmSandbox, hostPort: vmPort } = createSandboxVm({
            scopeContext: { chatKey: 'chat-A' },
            initialMirror: { revision: 1, chatKey: 'chat-A', chat: [{ mes: 'old A' }], variables: { chat: { owner: 'chat-A', leaked: true } } },
        });
        for (const msg of port.sent) vmPort.postMessage(msg);
        await new Promise((r) => setTimeout(r, 15));

        assert.deepEqual(plain(vmSandbox.getVariables({ type: 'chat' })), { owner: 'chat-B' });
        assert.equal(vmSandbox.SillyTavern.getContext().chatId, 'chat-B');
        assert.equal(vmSandbox.SillyTavern.getContext().variables.leaked, undefined);
        handle.dispose();
    });
});

test('P1-R6-02: late-arriving stale syncMirror after updateContext(chatB) is rejected pre-handshake, post-handshake, and in Prelude defense-in-depth', async () => {
    // 1. Pre-handshake: updateContext(chatB, epoch 2) followed by late Chat A syncMirror (rev 7, epoch 1)
    await withMockDomHost(async ({ container, completeHandshake }) => {
        const bridge = /** @type {any} */ ({
            getContextSnapshot: async (ctx) => ({
                revision: 1,
                chatId: ctx.stableChatId,
                chat: [{ mes: 'hello B' }],
                variables: { owner: 'B' },
            }),
        });
        const handle = mountTavernHelperSandbox({
            container, html: '<div></div>',
            context: { stableChatId: 'A', presetName: 'P1', characterId: 'Alice', chatRef: { kind: 'character', characterId: 'Alice', fileName: 'a.jsonl' } },
            contextEpoch: 1,
            initialMirror: { revision: 1, chatKey: 'A', chatId: 'A', variables: { chat: { owner: 'A' } } },
            bridge, headless: true,
        });

        handle.updateContext({ stableChatId: 'B', presetName: 'P2', characterId: 'Bob', chatRef: { kind: 'character', characterId: 'Bob', fileName: 'b.jsonl' } }, { contextEpoch: 2 });
        // Late stale Chat A mirror with inner contextEpoch: 1 and numeric revision 7 (no opts.contextEpoch!)
        handle.syncMirror({ chatKey: 'A', chatId: 'A', contextEpoch: 1, revision: 7, variables: { chat: { owner: 'A' } } }, 7);
        // Late stale Chat A mirror with NO epoch at all, only mismatched chatKey/presetName/characterId
        handle.syncMirror({ chatKey: 'A', chatId: 'A', revision: 8, variables: { chat: { owner: 'A-unversioned' } } }, 8);
        handle.syncMirror({ presetName: 'P1', revision: 9, variables: { preset: { owner: 'P1' } } }, 9);
        handle.syncMirror({ characterId: 'Alice', revision: 10, variables: { character: { owner: 'Alice' } } }, 10);

        const port = completeHandshake(handle.iframe);
        await new Promise((r) => setTimeout(r, 15));

        assert.equal(port.sent.filter((m) => m.type === 'mirror_sync').length, 0, 'pre-handshake stale Chat A mirrors must all be dropped');

        // Replay exact host messages into a real Prelude VM booted with Chat A
        const { sandbox: vmPre, hostPort: vmPrePort } = createSandboxVm({
            scopeContext: { chatKey: 'A', presetName: 'P1', characterId: 'Alice' },
            initialMirror: { revision: 1, chatKey: 'A', chatId: 'A', variables: { chat: { owner: 'A' } } },
        });
        for (const msg of port.sent) vmPrePort.postMessage(msg);
        await new Promise((r) => setTimeout(r, 15));

        assert.deepEqual(plain(vmPre.getVariables({ type: 'chat' })), { owner: 'B' }, 'Chat B rev 1 snapshot must apply cleanly after pre-handshake stale mirror drop');
        assert.equal(vmPre.SillyTavern.getContext().chatId, 'B');
        handle.dispose();
    });

    // 2. Post-handshake: updateContext(chatB, epoch 2) followed by late Chat A syncMirror (rev 7, epoch 1)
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

        // Replay post-handshake stream + Chat B rev 1 context_sync into real Prelude VM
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
    // Forged outer contextEpoch: 2 wrapping stale inner contextEpoch: 1
    defPort.postMessage({
        type: 'mirror_sync',
        transportSeq: 1,
        contextEpoch: 2,
        dataRevision: 7,
        mirror: { chatKey: 'B', chatId: 'B', contextEpoch: 1, revision: 7, variables: { chat: { owner: 'stale-inner-epoch' } } },
    });
    // Forged outer contextEpoch: 2 wrapping mismatched chatKey/chatId 'A'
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
    const prevDoc = globalThis.document;
    const prevWin = globalThis.window;
    const prevMC = globalThis.MessageChannel;
    const winListeners = new Map();
    const savedChats = [];
    const rpcResults = [];
    const sentToVm = [];
    const sentToHost = [];

    try {
        let vmPort = null;
        let hostPort = null;
        const vmWindowListeners = new Map();
        globalThis.window = /** @type {any} */ ({
            addEventListener(type, fn) { const l = winListeners.get(type) || []; l.push(fn); winListeners.set(type, l); },
            removeEventListener(type, fn) { const l = winListeners.get(type) || []; const i = l.indexOf(fn); if (i !== -1) l.splice(i, 1); },
        });
        globalThis.document = /** @type {any} */ ({
            createElement() {
                const attrs = {};
                return {
                    style: {}, attrs, srcdoc: '',
                    contentWindow: {
                        postMessage(data, _origin, transfer) {
                            if (data?.type === 'tt-th:port' && transfer?.[0]) {
                                vmPort = transfer[0];
                                for (const fn of (vmWindowListeners.get('message') || []).slice()) {
                                    fn({ data, ports: [vmPort] });
                                }
                            }
                        },
                    },
                    setAttribute(k, v) { attrs[k] = v; },
                    removeAttribute(k) { delete attrs[k]; },
                    remove() {},
                };
            },
        });
        globalThis.MessageChannel = /** @type {any} */ (class {
            constructor() {
                const p1 = {
                    onmessage: null, start() {}, close() {},
                    postMessage(m) {
                        const copy = structuredClone(m);
                        sentToVm.push(copy);
                        if (copy.type === 'rpc_res') rpcResults.push(copy);
                        queueMicrotask(() => p2.onmessage?.({ data: structuredClone(copy) }));
                    },
                };
                const p2 = {
                    onmessage: null, start() {}, close() {},
                    postMessage(m) {
                        const copy = structuredClone(m);
                        sentToHost.push(copy);
                        queueMicrotask(() => p1.onmessage?.({ data: structuredClone(copy) }));
                    },
                };
                this.port1 = p1;
                this.port2 = p2;
                hostPort = p1;
            }
        });

        const handle = mountTavernHelperSandbox({
            container: /** @type {any} */ ({ append() {}, prepend() {} }),
            html: '<div></div>',
            context: { stableChatId: 'B', characterId: 'Bob' },
            contextEpoch: 2,
            initialMirror: { revision: 1, chatKey: 'B', variables: { chat: { v: 1 } } },
            bridge: /** @type {any} */ ({}),
            onSaveChat: async (ctx) => { savedChats.push(ctx.stableChatId); },
            headless: true,
        });

        // Boot real Prelude VM from Controller's srcdoc CFG and complete handshake
        const cfgMatch = /const CFG = (\{[\s\S]*?\});\n/.exec(handle.iframe.srcdoc);
        assert.ok(cfgMatch);
        const cfg = JSON.parse(cfgMatch[1]);
        const sg = {
            console, setTimeout, clearTimeout, queueMicrotask, Promise, URL, TextEncoder, TextDecoder,
            Math, Date, JSON, Map, Set, WeakMap, Proxy, Reflect, Object, Array, Error, TypeError, RangeError,
            RegExp, Number, String, Boolean, Symbol, parseInt, parseFloat, isNaN, isFinite,
            encodeURIComponent, decodeURIComponent,
            parent: {
                postMessage(m) {
                    if (m?.type === 'tt-th:ready') {
                        for (const fn of (winListeners.get('message') || []).slice()) {
                            fn({ source: handle.iframe.contentWindow, data: m });
                        }
                    }
                },
            },
            addEventListener(t, f) { const l = vmWindowListeners.get(t) || []; l.push(f); vmWindowListeners.set(t, l); },
            removeEventListener(t, f) { const l = vmWindowListeners.get(t) || []; const i = l.indexOf(f); if (i !== -1) l.splice(i, 1); },
        };
        sg.window = sg;
        sg.globalThis = sg;
        const vctx = vm.createContext(sg);
        vm.runInContext(buildOfflineLibsSource(), vctx);
        vm.runInContext(buildTavernHelperPreludeSource({
            sessionNonce: cfg.nonce,
            initialContext: cfg.initialContext,
            initialMirror: cfg.initialMirror,
            scopeContext: cfg.scopeContext,
            iframeName: cfg.iframeName,
            contextEpoch: cfg.contextEpoch,
        }), vctx);
        assert.ok(hostPort && vmPort);

        // Non-reset syncMirror advances Controller & Prelude epoch from 2 -> 3
        handle.syncMirror(
            { chatKey: 'B', revision: 2, variables: { chat: { v: 2 } } },
            { reset: false, contextEpoch: 3 },
        );
        await new Promise((r) => setTimeout(r, 15));

        const mirrorMsg = sentToVm.find((m) => m.type === 'mirror_sync');
        assert.ok(mirrorMsg && mirrorMsg.contextEpoch === 3 && mirrorMsg.reset !== true);
        assert.deepEqual(plain(sg.getVariables({ type: 'chat' })), { v: 2 });

        // Subsequent saveChat() from Prelude MUST carry contextEpoch: 3 and succeed on Controller!
        const saveRes = await sg.SillyTavern.getContext().saveChat();
        assert.equal(saveRes, true);
        const saveRpc = sentToHost.find((m) => m.type === 'rpc' && m.method === 'saveChat');
        assert.equal(saveRpc?.contextEpoch, 3, 'saveChat must carry updated contextEpoch 3 after non-reset mirror_sync');
        assert.deepEqual(savedChats, ['B']);
        assert.equal(rpcResults.at(-1)?.ok, true);
        handle.dispose();
    } finally {
        globalThis.document = prevDoc;
        globalThis.window = prevWin;
        globalThis.MessageChannel = prevMC;
    }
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
async function withWiredControllerAndPrelude(mountOpts, fn) {
    const prevDoc = globalThis.document;
    const prevWin = globalThis.window;
    const prevMC = globalThis.MessageChannel;
    const winListeners = new Map();
    const sentToVm = [];
    const sentToHost = [];
    const vmWindowListeners = new Map();

    try {
        globalThis.window = /** @type {any} */ ({
            addEventListener(type, fnListener) { const l = winListeners.get(type) || []; l.push(fnListener); winListeners.set(type, l); },
            removeEventListener(type, fnListener) { const l = winListeners.get(type) || []; const i = l.indexOf(fnListener); if (i !== -1) l.splice(i, 1); },
        });
        globalThis.document = /** @type {any} */ ({
            createElement() {
                const attrs = {};
                return {
                    style: {}, attrs, srcdoc: '',
                    contentWindow: {
                        postMessage(data, _origin, transfer) {
                            if (data?.type === 'tt-th:port' && transfer?.[0]) {
                                for (const l of (vmWindowListeners.get('message') || []).slice()) l({ data, ports: [transfer[0]] });
                            }
                        },
                    },
                    setAttribute(k, v) { attrs[k] = v; },
                    removeAttribute(k) { delete attrs[k]; },
                    remove() {},
                };
            },
        });
        globalThis.MessageChannel = /** @type {any} */ (class {
            constructor() {
                const p1 = {
                    onmessage: null, start() {}, close() {},
                    postMessage(m) {
                        const copy = structuredClone(m);
                        sentToVm.push(copy);
                        queueMicrotask(() => p2.onmessage?.({ data: structuredClone(copy) }));
                    },
                };
                const p2 = {
                    onmessage: null, start() {}, close() {},
                    postMessage(m) {
                        const copy = structuredClone(m);
                        sentToHost.push(copy);
                        queueMicrotask(() => p1.onmessage?.({ data: structuredClone(copy) }));
                    },
                };
                this.port1 = p1;
                this.port2 = p2;
            }
        });

        const handle = mountTavernHelperSandbox({
            container: /** @type {any} */ ({ append() {}, prepend() {} }),
            html: '<div></div>',
            headless: true,
            ...mountOpts,
        });

        const cfgMatch = /const CFG = (\{[\s\S]*?\});\n/.exec(handle.iframe.srcdoc);
        assert.ok(cfgMatch);
        const cfg = JSON.parse(cfgMatch[1]);
        let readyPacket = null;
        const sg = {
            console, setTimeout, clearTimeout, queueMicrotask, Promise, URL, TextEncoder, TextDecoder,
            Math, Date, JSON, Map, Set, WeakMap, Proxy, Reflect, Object, Array, Error, TypeError, RangeError,
            RegExp, Number, String, Boolean, Symbol, parseInt, parseFloat, isNaN, isFinite,
            encodeURIComponent, decodeURIComponent,
            parent: { postMessage(m) { readyPacket = m; } },
            addEventListener(t, f) { const l = vmWindowListeners.get(t) || []; l.push(f); vmWindowListeners.set(t, l); },
            removeEventListener(t, f) { const l = vmWindowListeners.get(t) || []; const i = l.indexOf(f); if (i !== -1) l.splice(i, 1); },
        };
        sg.window = sg;
        sg.globalThis = sg;
        const vctx = vm.createContext(sg);
        vm.runInContext(buildOfflineLibsSource(), vctx);
        vm.runInContext(buildTavernHelperPreludeSource({
            sessionNonce: cfg.nonce,
            initialContext: cfg.initialContext,
            initialMirror: cfg.initialMirror,
            scopeContext: cfg.scopeContext,
            iframeName: cfg.iframeName,
            contextEpoch: cfg.contextEpoch,
        }), vctx);

        const completeHandshake = () => {
            assert.ok(readyPacket && readyPacket.type === 'tt-th:ready');
            for (const l of (winListeners.get('message') || []).slice()) {
                l({ source: handle.iframe.contentWindow, data: readyPacket });
            }
        };
        const flush = () => new Promise((r) => setTimeout(r, 20));
        try {
            await fn({ handle, sandbox: sg, completeHandshake, sentToVm, sentToHost, flush });
        } finally {
            handle.dispose();
        }
    } finally {
        globalThis.document = prevDoc;
        globalThis.window = prevWin;
        globalThis.MessageChannel = prevMC;
    }
}

test('R10-02 (P1-R9-02): pre-handshake scriptMeta-only update MUST NOT clobber queued data mirror or lower chatDataRevision baseline', async () => {
    const savedChats = [];
    const mirror = (rev, ep) => ({ chatKey: 'B', revision: rev, contextEpoch: ep, variables: { chat: { v: rev } } });

    await withWiredControllerAndPrelude(
        {
            context: { stableChatId: 'B', characterId: 'Bob', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'g-r1002' },
            contextEpoch: 2,
            initialMirror: {
                revision: 5,
                chatKey: 'B',
                scriptMeta: { scriptId: 'g-r1002', scriptName: 'G1002', buttons: [{ name: 'Initial', visible: true }] },
                variables: { chat: { v: 5 } },
            },
            bridge: /** @type {any} */ ({}),
            onSaveChat: async (ctx) => { savedChats.push(ctx.stableChatId); },
        },
        async ({ handle, sandbox, completeHandshake, sentToVm, flush }) => {
            // Exact Repro before handshake: rev 10 -> scriptMeta-only buttons -> stale rev 6 epoch 99
            handle.syncMirror(mirror(10, 2));
            handle.syncMirror({ scriptMeta: { scriptId: 'g-r1002', buttons: [] } });
            handle.syncMirror(mirror(6, 99));

            completeHandshake();
            await flush();

            const sentMirrors = sentToVm.filter((m) => m.type === 'mirror_sync');
            assert.equal(sentMirrors.some((m) => m.contextEpoch === 99 || m.mirror?.variables?.chat?.v === 6), false, 'stale rev 6 epoch 99 must be rejected pre-handshake');
            assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 10 }, 'Prelude MUST receive preserved rev 10 data mirror');
            assert.deepEqual(plain(sandbox.getScriptButtons()), [], 'Prelude MUST also receive pre-handshake scriptMeta buttons update');

            const saveOk = await sandbox.SillyTavern.getContext().saveChat();
            assert.equal(saveOk, true, 'Controller & Prelude MUST stay aligned at epoch 2 (NOT poisoned to 99)');
            assert.deepEqual(savedChats, ['B']);
        },
    );
});

test('R10-03 (P1-R9-03): top-level and nested script identity fields mismatching bound script are rejected by Host and Prelude and never mutate script identity', async () => {
    const savedChats = [];
    await withWiredControllerAndPrelude(
        {
            context: { stableChatId: 'B', characterId: 'Bob', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'own' },
            contextEpoch: 2,
            initialMirror: {
                revision: 5,
                chatKey: 'B',
                scriptMeta: { scriptId: 'own', scriptName: 'Own Global', buttons: [{ name: 'Safe', visible: true }] },
                variables: { chat: { v: 5 }, script: { own: { secret: 'mine' } } },
            },
            bridge: /** @type {any} */ ({}),
            onSaveChat: async (ctx) => { savedChats.push(ctx.stableChatId); },
        },
        async ({ handle, sandbox, completeHandshake, sentToVm, flush }) => {
            completeHandshake();
            await flush();

            // Exact Repro on Host Controller: top-level scriptId/scriptScopeKind/scriptOwnerId mismatch with matching scriptMeta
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
            await flush();

            assert.equal(sentToVm.filter((m) => m.type === 'mirror_sync').length, 0, 'Host Controller must reject all top-level/nested script identity mismatches');
            assert.equal(sandbox.getScriptId(), 'own');
            assert.deepEqual(plain(sandbox.getVariables({ type: 'script' })), { secret: 'mine' });
            assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 5 });
            assert.equal(await sandbox.SillyTavern.getContext().saveChat(), true, 'Controller & Prelude must remain at epoch 2');
            assert.deepEqual(savedChats, ['B']);
        },
    );

    // Direct Prelude defense-in-depth: top-level mismatch in mirror_sync AND context_identity_sync MUST be rejected and NEVER mutate bound script identity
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
    hostPort.postMessage({
        type: 'context_identity_sync',
        replace: true,
        contextEpoch: 99,
        scopeContext: { chatKey: 'B', scriptId: 'other', scriptScopeKind: 'character', scriptOwnerId: 'Alice' },
    });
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

test('R11-02 (P1-R10-02 + P2-R10-04): versioned scriptMeta-only payload preserves pre-handshake rev 10 queue/baseline and syncContext preserves rev 10 chat data for newly mounted scripts', async () => {
    // Part 1 (P1-R10-02): Pre-handshake rev 10 -> versioned scriptMeta-only ({ dataRevision: 11 } AND { revision: 11 }) -> stale rev 6 epoch 99 MUST be rejected!
    for (const metaCall of [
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
                handle.syncMirror({ chatKey: 'B', revision: 10, variables: { chat: { v: 10 } } });
                metaCall(handle);
                handle.syncMirror({ chatKey: 'B', revision: 6, contextEpoch: 99, variables: { chat: { v: 6 } } });

                completeHandshake();
                await flush();

                const sentMirrors = sentToVm.filter((m) => m.type === 'mirror_sync');
                assert.equal(sentMirrors.some((m) => m.contextEpoch === 99 || m.mirror?.variables?.chat?.v === 6), false, 'stale rev 6 epoch 99 MUST be rejected after versioned scriptMeta-only');
                assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 10 }, 'pre-handshake rev 10 chat data MUST survive versioned scriptMeta-only');
                assert.deepEqual(plain(sandbox.getScriptButtons()), [], 'versioned scriptMeta-only buttons update MUST still apply');

                // Real rev 11 chat data afterwards MUST still succeed (proving scriptMeta dataRevision:11 did NOT raise chatDataRevision to 11!)
                handle.syncMirror({ chatKey: 'B', revision: 11, contextEpoch: 2, variables: { chat: { v: 11 } } });
                await flush();
                assert.deepEqual(plain(sandbox.getVariables({ type: 'chat' })), { v: 11 }, 'real rev 11 chat update must still succeed');
                assert.equal(await sandbox.SillyTavern.getContext().saveChat(), true);
                assert.deepEqual(savedChats, ['B']);
            },
        );
    }

    // Part 2 (P2-R10-04): Runtime syncContext(ctx, { scriptMeta: { buttons: [] } }) MUST preserve rev 10 chat data for newly mounted scripts!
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

test('R11-04 (P1-R10-04): Controller updateContext rejects foreign scriptId without bumping epoch or breaking saveChat, and Prelude rejects context_identity_sync with foreign scopeContext.scriptMeta.scriptId', async () => {
    // Repro A: Mounted script is `own` -> handle.updateContext({ ...ctx, scriptId: 'other' }, { contextEpoch: 3 }) rejected without bumping epoch or breaking saveChat()
    const savedChats = [];
    const ctx = { stableChatId: 'B', characterId: 'Bob', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'own' };
    await withWiredControllerAndPrelude(
        {
            context: ctx,
            contextEpoch: 2,
            initialMirror: {
                revision: 5,
                chatKey: 'B',
                scriptMeta: { scriptId: 'own', scriptName: 'Own', buttons: [] },
                variables: { chat: { v: 5 } },
            },
            bridge: /** @type {any} */ ({}),
            onSaveChat: async (c) => { savedChats.push(c.stableChatId); },
        },
        async ({ handle, sandbox, completeHandshake, sentToVm, flush }) => {
            completeHandshake();
            await flush();

            assert.equal(handle.updateContext({ ...ctx, scriptId: 'other' }, { contextEpoch: 3 }), false, 'foreign top-level scriptId must be rejected with false');
            assert.equal(handle.updateContext({ ...ctx, scriptMeta: { scriptId: 'other' } }, { contextEpoch: 3 }), false, 'foreign nested scriptMeta.scriptId must be rejected with false');
            assert.equal(handle.updateContext({ ...ctx, identity: { scriptId: 'other' } }, { contextEpoch: 3 }), false, 'foreign nested identity.scriptId must be rejected with false');
            await flush();

            assert.equal(sentToVm.filter((m) => m.type === 'context_identity_sync').length, 0, 'rejected updateContext MUST NOT emit context_identity_sync');
            assert.equal(await sandbox.SillyTavern.getContext().saveChat(), true, 'saveChat MUST still succeed (Controller & Prelude epochs stayed aligned at 2)');
            assert.deepEqual(savedChats, ['B']);
        },
    );

    // Repro B: Direct Prelude context_identity_sync with scopeContext.scriptMeta.scriptId = 'other' MUST NOT bump Prelude epoch from 2 to 99!
    const rpcLog = [];
    const { sandbox, hostPort } = createSandboxVm({
        scopeContext: { chatKey: 'B', characterId: 'Bob', scriptScopeKind: 'global', scriptOwnerId: '', scriptId: 'own' },
        contextEpoch: 2,
        initialMirror: {
            revision: 5,
            chatKey: 'B',
            scriptMeta: { scriptId: 'own', scriptName: 'Own', buttons: [] },
            variables: { chat: { v: 5 } },
        },
        rpcHandler(msg) { rpcLog.push(msg); return true; },
    });

    hostPort.postMessage({
        type: 'context_identity_sync',
        replace: true,
        contextEpoch: 99,
        scopeContext: { chatKey: 'B', scriptMeta: { scriptId: 'other' } },
    });
    hostPort.postMessage({
        type: 'context_identity_sync',
        replace: true,
        contextEpoch: 99,
        scopeContext: { chatKey: 'B', scriptMeta: { chatKey: 'A' } },
    });
    await new Promise((r) => setTimeout(r, 15));

    assert.equal(sandbox.getScriptId(), 'own');
    await sandbox.SillyTavern.getContext().saveChat();
    assert.equal(rpcLog.at(-1)?.contextEpoch, 2, 'Prelude epoch MUST stay 2 (NOT bumped to 99 by foreign scopeContext.scriptMeta.scriptId)');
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

test('R11-07 (P1-R10-07): raw snapshot DTO same-rev hydration reads ONLY presetVariables (never chat variables.preset) and never mutates scriptMeta.buttons', async () => {
    // 1. Live wired Controller + Prelude via getContextSnapshot() returning raw Rust DTO during Preset Q pending hydration
    let snapResponse = null;
    const bridge = /** @type {any} */ ({
        getContextSnapshot: async () => snapResponse,
    });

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
            bridge,
        },
        async ({ sandbox, completeHandshake, flush }) => {
            // Raw Rust DTO has BOTH a chat variable named "preset" ({ game: 1 }), real presetVariables ({ correct: 2 }), AND poisoned scriptMeta.buttons!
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

    // 2. Raw Rust DTO carrying ONLY chat variables.preset ({ game: 1 }) WITHOUT presetVariables MUST be rejected (no false match)!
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

    // 3. Direct syncMirror / mirror_sync path carrying raw DTO fields + scriptMeta.buttons ALSO reads ONLY presetVariables and preserves buttons!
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

test('R12-05 (Item E): pre-handshake raw DTO rev 10 merged with raw DTO rev 10 preset hydration yields exact chat:{v:10} and preset:{q:1} without polluting chat variables', async () => {
    await withWiredControllerAndPrelude(
        {
            context: { stableChatId: 'B', presetName: 'Q', characterId: 'Bob' },
            contextEpoch: 2,
            initialMirror: { revision: 5, chatKey: 'B', presetName: 'Q', variables: { chat: { v: 5 } } },
            bridge: /** @type {any} */ ({}),
        },
        async ({ handle, sandbox, completeHandshake, flush }) => {
            // Exact Item E repro: raw DTO queued in pendingMirrorSync -> same-rev raw DTO preset hydration merged
            handle.syncMirror({ revision: 10, globalVariables: {}, variables: { v: 10 } });
            handle.syncMirror({ revision: 10, presetVariables: { q: 1 }, variables: { v: 999 } });
            // Also merge characterVariables and charWorldbooks on the same raw DTO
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
