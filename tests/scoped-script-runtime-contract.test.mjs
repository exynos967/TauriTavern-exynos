import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import path from 'node:path';
import vm from 'node:vm';

import { TAVERN_SCRIPT_SANDBOX_ATTR, buildScopeContext, validateMirrorIdentityAndEpoch } from '../src/tauri/main/services/tavern-helper/protocol.js';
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
import { buildOfflineLibsSource } from '../src/tauri/main/services/tavern-helper/offline-libs.js';
import { buildTavernHelperPreludeSource } from '../src/tauri/main/services/tavern-helper/sandbox-prelude.js';
import {
    buildHeadlessScriptHtml,
    createEmptyResetMirror,
    createScopedScriptRuntime,
    detectEsmScript,
    isScriptApproved,
    isScriptEffectivelyEnabled,
    makeScriptKey,
    projectSnapshotToMirror,
} from '../src/tauri/main/services/tavern-helper/scoped-script-runtime.js';

function makeScript(overrides = {}) {
    return {
        id: 'script-1',
        scopeKind: 'character',
        ownerId: 'Alice',
        parentId: null,
        isFolder: false,
        name: 'MVU Tracker',
        enabled: true,
        effectiveEnabled: true,
        content: 'console.log("hello");',
        contentSha256: 'aaaa1111bbbb2222',
        approvedSha256: null,
        info: '',
        buttonEnabled: true,
        buttons: [{ name: 'Sync', visible: true }],
        data: {},
        exportWith: { data: true, button: true },
        displayOrder: 0,
        updatedAtMs: 1,
        ...overrides,
    };
}

test('detectEsmScript recognizes compact ESM forms and ignores strings, comments, and dynamic import()', () => {
    const esmCases = [
        'import"x"',
        "import'x'",
        'import*as a from"x"',
        'import{a}from"x"',
        'import x,{a}from"x"',
        'import type { Foo } from "x"',
        'import type Foo from "x"',
        'export{a}',
        'export*from"x"',
        'export default"x"',
        'export default{a:1}',
        'export default(x)=>x',
        'export const version = 1;',
        'export let x = 2;',
        'export var y = 3;',
        'export function run(){}',
        'export class State{}',
        'export async function sync(){}',
        'console.log(import.meta.url);',
        'console.log(`${import.meta.url}`);',
        "import { z } from 'zod';\nconst x = z.string();",
    ];
    for (const src of esmCases) {
        assert.equal(detectEsmScript(src), true, `Expected ESM: ${src}`);
    }

    const classicCases = [
        '// import foo from "bar"\nconsole.log("classic");',
        '/* export default 1 */\n(function(){})()',
        'const m = await import("https://esm.sh/lodash");',
        'import("dynamic-only");',
        'import ("dynamic-spaced");',
        'const s = "import { a } from \'mod\'; export default { a: 1 }; import.meta";',
        'const t = `export{a}; import"x"`;',
        'const o = { export: 1, import: 2 }; console.log(o.import.meta);',
        'const re = /"import"/; console.log(re.test("x"));',
    ];
    for (const src of classicCases) {
        assert.equal(detectEsmScript(src), false, `Expected classic: ${src}`);
    }

    const esmHtml = buildHeadlessScriptHtml(makeScript({ id: 'esm-1', content: 'import{a}from"lodash";' }));
    assert.ok(esmHtml.includes('<script type="module"'));
    const classicHtml = buildHeadlessScriptHtml(makeScript({ id: 'cls-1', content: 'window.x = import("./lazy.js");' }));
    assert.ok(!classicHtml.includes('type="module"'));
});

test('ScopedScriptRuntime enforces composite keys, SHA-256 gate, single targeted button dispatch, and fresh button updates', async () => {
    /** @type {Record<string, any[]>} */
    const store = {
        'global:': [makeScript({
            id: 'shared-id',
            scopeKind: 'global',
            ownerId: '',
            name: 'Global Helper',
            contentSha256: 'sha-global',
            approvedSha256: 'sha-global',
            buttons: [{ name: 'GlobalBtn', visible: true }],
        })],
        'preset:PresetA': [makeScript({
            id: 'p-a',
            scopeKind: 'preset',
            ownerId: 'PresetA',
            name: 'PresetA Script',
            contentSha256: 'sha-pa',
            approvedSha256: 'sha-pa',
            buttons: [{ name: 'PresetBtn', visible: true }],
        })],
        'preset:PresetB': [],
        'character:Alice': [makeScript({
            id: 'shared-id', // Intentionally collides with global script external ID!
            scopeKind: 'character',
            ownerId: 'Alice',
            name: 'Alice MVU',
            contentSha256: 'sha-alice-v1',
            approvedSha256: null,
            buttons: [{ name: 'Status', visible: true }],
        })],
        'character:Bob': [makeScript({
            id: 'c-bob',
            scopeKind: 'character',
            ownerId: 'Bob',
            name: 'Bob Hud',
            contentSha256: 'sha-bob',
            approvedSha256: 'sha-bob',
            buttons: [{ name: 'Inventory', visible: true }],
        })],
    };

    const mounted = new Map();
    const disposedKeys = [];
    const emittedBridgeEvents = [];
    const updatedButtons = [];
    /** @type {Set<(evt: { type: string; args: unknown[] }) => void>} */
    const wildcardSubscribers = new Set();

    const mockBridge = /** @type {any} */ ({
        async listScopeScripts(scope, ownerId) {
            return (store[`${scope}:${ownerId}`] || []).map((s) => ({ ...s, buttons: [...s.buttons] }));
        },
        async approveScript({ scope, ownerId, id, expectedSha256 }) {
            const hit = (store[`${scope}:${ownerId}`] || []).find((s) => s.id === id);
            assert.ok(hit, `missing script ${scope}:${ownerId}:${id}`);
            assert.equal(hit.contentSha256, expectedSha256);
            hit.approvedSha256 = expectedSha256;
            return hit;
        },
        async revokeScriptApproval({ scope, ownerId, id }) {
            const hit = (store[`${scope}:${ownerId}`] || []).find((s) => s.id === id);
            assert.ok(hit, `missing script ${scope}:${ownerId}:${id}`);
            hit.approvedSha256 = null;
            return hit;
        },
        async updateScriptButtons({ scope, ownerId, id, buttons }) {
            updatedButtons.push({ scope, ownerId, id, buttons });
            const hit = (store[`${scope}:${ownerId}`] || []).find((s) => s.id === id);
            if (hit) hit.buttons = buttons;
            return hit;
        },
        subscribeEvents(type, fn) {
            if (type === '*') wildcardSubscribers.add(fn);
            return () => wildcardSubscribers.delete(fn);
        },
        emitEvent(type, ...args) {
            emittedBridgeEvents.push({ type, args });
            for (const fn of wildcardSubscribers) fn({ type, args });
        },
    });

    const mountSandbox = (opts) => {
        assert.equal(opts.sandboxAttr, TAVERN_SCRIPT_SANDBOX_ATTR);
        assert.equal(opts.headless, true);
        assert.ok(!/allow-same-origin/i.test(opts.sandboxAttr));

        const key = makeScriptKey(opts.context.scriptScopeKind, opts.context.scriptOwnerId, opts.context.scriptId);
        const events = [];
        const mirrors = [];
        let liveContext = opts.context;
        // Real sandbox-host-controller subscribes to wildcard bridge events!
        const unsub = opts.bridge.subscribeEvents('*', (evt) => {
            events.push({ type: evt.type, args: evt.args });
        });
        const handle = {
            iframe: /** @type {any} */ ({}),
            events,
            mirrors,
            getContext: opts.getContext,
            getLiveContext: () => liveContext,
            onReplaceScriptButtons: opts.onReplaceScriptButtons,
            onViolation: opts.onViolation,
            updateContext(nextCtx) { liveContext = nextCtx; },
            updateThemeVars() {},
            syncMirror(m) { mirrors.push(m); },
            sendEvent(type, args = []) { events.push({ type, args }); },
            emitEvent(type, args = []) { events.push({ type, args }); },
            dispose() {
                unsub();
                mounted.delete(key);
                disposedKeys.push(key);
            },
        };
        mounted.set(key, handle);
        return handle;
    };

    const runtime = createScopedScriptRuntime({
        container: /** @type {any} */ ({}),
        bridge: mockBridge,
        mountSandbox,
    });

    const kGlobalShared = makeScriptKey('global', '', 'shared-id');
    const kPresetA = makeScriptKey('preset', 'PresetA', 'p-a');
    const kAliceShared = makeScriptKey('character', 'Alice', 'shared-id');
    const kBob = makeScriptKey('character', 'Bob', 'c-bob');

    // 1. Global + PresetA mount; unapproved Alice script with identical external id `shared-id` stays pending!
    const snap1 = await runtime.syncContext({ presetName: 'PresetA', characterId: 'Alice', characterName: 'Alice', stableChatId: 'chat-1' });
    assert.deepEqual(Array.from(mounted.keys()).sort(), [kGlobalShared, kPresetA].sort());
    assert.equal(snap1.pendingApprovals.length, 1);
    assert.equal(snap1.pendingApprovals[0].id, 'shared-id');
    assert.equal(isScriptApproved(snap1.pendingApprovals[0]), false);
    assert.deepEqual(snap1.visibleButtons.map((b) => b.name), ['GlobalBtn', 'PresetBtn']);

    // 2. Approve Alice's `shared-id` via composite key -> mounts alongside global `shared-id` with zero collision!
    const snap2 = await runtime.approveScript({ scope: 'character', ownerId: 'Alice', id: 'shared-id', expectedSha256: 'sha-alice-v1' });
    assert.deepEqual(Array.from(mounted.keys()).sort(), [kAliceShared, kGlobalShared, kPresetA].sort());
    assert.equal(snap2.pendingApprovals.length, 0);
    assert.deepEqual(snap2.visibleButtons.map((b) => b.name), ['GlobalBtn', 'PresetBtn', 'Status']);

    // 3. triggerButton with real wildcard bridge subscribers dispatches EXACTLY ONCE to owning iframe only!
    runtime.triggerButton({ scope: 'character', ownerId: 'Alice', id: 'shared-id' }, 'Status');
    assert.deepEqual(
        mounted.get(kAliceShared).events,
        [{ type: 'script_button:shared-id:Status', args: ['Status'] }],
    );
    assert.deepEqual(mounted.get(kGlobalShared).events, []);
    assert.equal(emittedBridgeEvents.length, 0);

    // 4. Fresh authoritative record lookup in onReplaceScriptButtons after syncContext refreshes records!
    await runtime.syncContext({ presetName: 'PresetA', characterId: 'Alice', characterName: 'Alice', stableChatId: 'chat-1' });
    await mounted.get(kAliceShared).onReplaceScriptButtons('shared-id', [{ name: 'UpdatedStatus', visible: true }]);
    assert.deepEqual(updatedButtons.at(-1), {
        scope: 'character',
        ownerId: 'Alice',
        id: 'shared-id',
        buttons: [{ name: 'UpdatedStatus', visible: true }],
    });
    assert.ok(runtime.getSnapshot().visibleButtons.some((b) => b.scriptKey === kAliceShared && b.name === 'UpdatedStatus'));

    // 5. Switching character Alice -> Bob tears down ONLY Alice; global & PresetA stay alive!
    disposedKeys.length = 0;
    await runtime.syncContext({ presetName: 'PresetA', characterId: 'Bob', characterName: 'Bob', stableChatId: 'chat-bob' });
    assert.deepEqual(disposedKeys, [kAliceShared]);
    assert.deepEqual(Array.from(mounted.keys()).sort(), [kBob, kGlobalShared, kPresetA].sort());

    // 6. Switching preset PresetA -> PresetB tears down ONLY PresetA!
    disposedKeys.length = 0;
    await runtime.syncContext({ presetName: 'PresetB', characterId: 'Bob', characterName: 'Bob', stableChatId: 'chat-bob' });
    assert.deepEqual(disposedKeys, [kPresetA]);
    assert.deepEqual(Array.from(mounted.keys()).sort(), [kBob, kGlobalShared].sort());

    // 7. Violation surfaces and clears cleanly
    mounted.get(kBob).onViolation({
        code: 'TAVERN_HELPER_SANDBOX_VIOLATION',
        message: 'Blocked parent.$',
        operation: 'window.parent.$',
    });
    assert.equal(runtime.getSnapshot().violations.length, 1);
    runtime.clearViolations();
    assert.equal(runtime.getSnapshot().violations.length, 0);

    runtime.dispose();
    assert.equal(mounted.size, 0);
});

test('same-character chat switch tears down & remounts character scripts and updates persistent global context', async () => {
    const store = {
        'global:': [makeScript({
            id: 'g-persist',
            scopeKind: 'global',
            ownerId: '',
            name: 'Persistent Global',
            contentSha256: 'sha-g',
            approvedSha256: 'sha-g',
        })],
        'character:Alice': [makeScript({
            id: 'c-alice',
            scopeKind: 'character',
            ownerId: 'Alice',
            name: 'Alice Tracker',
            contentSha256: 'sha-a',
            approvedSha256: 'sha-a',
        })],
    };

    /** @type {Array<{ key: string; mountSeq: number; chatId: string | undefined; getContext: () => any; updatedContexts: any[]; disposed: boolean }>} */
    const mounts = [];
    let mountSeq = 0;

    const bridge = /** @type {any} */ ({
        async listScopeScripts(scope, ownerId) {
            return (store[`${scope}:${ownerId}`] || []).map((s) => ({ ...s }));
        },
        emitEvent() {},
    });

    const runtime = createScopedScriptRuntime({
        container: /** @type {any} */ ({}),
        bridge,
        mountSandbox(opts) {
            const key = makeScriptKey(opts.context.scriptScopeKind, opts.context.scriptOwnerId, opts.context.scriptId);
            const rec = {
                key,
                mountSeq: ++mountSeq,
                chatId: opts.context.stableChatId,
                getContext: opts.getContext,
                updatedContexts: [],
                disposed: false,
            };
            mounts.push(rec);
            return /** @type {any} */ ({
                iframe: {},
                updateContext(nextCtx) { rec.updatedContexts.push(nextCtx); },
                updateThemeVars() {},
                syncMirror() {},
                sendEvent() {},
                emitEvent() {},
                dispose() { rec.disposed = true; },
            });
        },
    });

    // Mount in Alice / chat one
    await runtime.syncContext({
        characterId: 'Alice',
        characterName: 'Alice',
        stableChatId: 'chat-one',
        chatRef: { kind: 'character', characterId: 'Alice', fileName: 'one.jsonl' },
    });
    const kGlobalPersist = makeScriptKey('global', '', 'g-persist');
    const kAlice = makeScriptKey('character', 'Alice', 'c-alice');
    const globalMount = mounts.find((m) => m.key === kGlobalPersist);
    const aliceChatOneMount = mounts.find((m) => m.key === kAlice);
    assert.ok(globalMount && aliceChatOneMount);
    assert.equal(aliceChatOneMount.chatId, 'chat-one');
    assert.equal(globalMount.getContext().stableChatId, 'chat-one');

    // Switch to chat two on the SAME character Alice!
    await runtime.syncContext({
        characterId: 'Alice',
        characterName: 'Alice',
        stableChatId: 'chat-two',
        chatRef: { kind: 'character', characterId: 'Alice', fileName: 'two.jsonl' },
    });

    // Character script from chat one MUST be torn down and remounted bound to chat two!
    assert.equal(aliceChatOneMount.disposed, true);
    const aliceMounts = mounts.filter((m) => m.key === kAlice);
    assert.equal(aliceMounts.length, 2);
    assert.equal(aliceMounts[1].disposed, false);
    assert.equal(aliceMounts[1].chatId, 'chat-two');
    assert.equal(aliceMounts[1].getContext().stableChatId, 'chat-two');

    // Persistent global script MUST stay alive (not disposed) AND resolve live context for chat two!
    assert.equal(globalMount.disposed, false);
    assert.equal(mounts.filter((m) => m.key === kGlobalPersist).length, 1);
    assert.equal(globalMount.getContext().stableChatId, 'chat-two');
    assert.equal(globalMount.getContext().chatRef.fileName, 'two.jsonl');
    assert.equal(globalMount.updatedContexts.at(-1)?.stableChatId, 'chat-two');

    runtime.dispose();
});

test('disabled parent folder (effectiveEnabled: false) prevents child script execution and approval prompts', async () => {
    const mountedKeys = new Set();
    const bridge = /** @type {any} */ ({
        async listScopeScripts(scope, ownerId) {
            if (scope === 'character' && ownerId === 'Alice') {
                return [
                    makeScript({
                        id: 'folder-1',
                        isFolder: true,
                        enabled: false,
                        effectiveEnabled: false,
                        content: '',
                        contentSha256: '',
                    }),
                    makeScript({
                        id: 'child-approved',
                        parentId: 'folder-1',
                        enabled: true,
                        effectiveEnabled: false,
                        contentSha256: 'sha-child-1',
                        approvedSha256: 'sha-child-1',
                        buttons: [{ name: 'HiddenBtn', visible: true }],
                    }),
                    makeScript({
                        id: 'child-unapproved',
                        parentId: 'folder-1',
                        enabled: true,
                        effectiveEnabled: false,
                        contentSha256: 'sha-child-2',
                        approvedSha256: null,
                    }),
                    makeScript({
                        id: 'sibling-enabled',
                        parentId: null,
                        enabled: true,
                        effectiveEnabled: true,
                        contentSha256: 'sha-sib',
                        approvedSha256: 'sha-sib',
                        buttons: [{ name: 'ActiveBtn', visible: true }],
                    }),
                ];
            }
            return [];
        },
        emitEvent() {},
    });

    const runtime = createScopedScriptRuntime({
        container: /** @type {any} */ ({}),
        bridge,
        mountSandbox(opts) {
            const key = makeScriptKey(opts.context.scriptScopeKind, opts.context.scriptOwnerId, opts.context.scriptId);
            mountedKeys.add(key);
            return /** @type {any} */ ({
                iframe: {},
                updateContext() {},
                updateThemeVars() {},
                syncMirror() {},
                sendEvent() {},
                emitEvent() {},
                dispose() { mountedKeys.delete(key); },
            });
        },
    });

    const snap = await runtime.syncContext({ characterId: 'Alice', characterName: 'Alice', stableChatId: 'c1' });
    assert.equal(isScriptEffectivelyEnabled(snap.activeScripts.find((s) => s.id === 'child-approved')), false);
    assert.deepEqual(Array.from(mountedKeys), [makeScriptKey('character', 'Alice', 'sibling-enabled')]);
    assert.equal(snap.pendingApprovals.length, 0);
    assert.deepEqual(snap.visibleButtons.map((b) => b.name), ['ActiveBtn']);

    runtime.dispose();
});

test('ScopedScriptRuntime drops stale out-of-order syncContext results during rapid character switch', async () => {
    /** @type {Array<() => void>} */
    const releaseAlice = [];
    const mountedKeys = new Set();
    const bridge = /** @type {any} */ ({
        async listScopeScripts(scope, ownerId) {
            if (scope === 'character' && ownerId === 'Alice') {
                await new Promise((resolve) => releaseAlice.push(resolve));
                return [makeScript({ id: 'c-alice', ownerId: 'Alice', contentSha256: 's1', approvedSha256: 's1' })];
            }
            if (scope === 'character' && ownerId === 'Bob') {
                return [makeScript({ id: 'c-bob', ownerId: 'Bob', contentSha256: 's2', approvedSha256: 's2' })];
            }
            return [];
        },
        emitEvent() {},
    });

    const runtime = createScopedScriptRuntime({
        container: /** @type {any} */ ({}),
        bridge,
        mountSandbox: (opts) => {
            const key = makeScriptKey(opts.context.scriptScopeKind, opts.context.scriptOwnerId, opts.context.scriptId);
            mountedKeys.add(key);
            return /** @type {any} */ ({
                iframe: {},
                updateContext() {},
                updateThemeVars() {},
                syncMirror() {},
                sendEvent() {},
                emitEvent() {},
                dispose() { mountedKeys.delete(key); },
            });
        },
    });

    const pAlice = runtime.syncContext({ characterId: 'Alice', characterName: 'Alice', stableChatId: 'c-a' });
    const pBob = runtime.syncContext({ characterId: 'Bob', characterName: 'Bob', stableChatId: 'c-b' });
    await pBob;
    assert.deepEqual(Array.from(mountedKeys), [makeScriptKey('character', 'Bob', 'c-bob')]);

    releaseAlice.forEach((fn) => fn());
    await pAlice;
    assert.deepEqual(Array.from(mountedKeys), [makeScriptKey('character', 'Bob', 'c-bob')]);
    runtime.dispose();
});

test('async epoch out-of-order protection discards slow Chat A snapshot after fast Chat B switch', async () => {
    const store = {
        'global:': [makeScript({ id: 'g-1', scopeKind: 'global', ownerId: '', contentSha256: 'sha-g', approvedSha256: 'sha-g' })],
        'character:Alice': [makeScript({ id: 'c-a', scopeKind: 'character', ownerId: 'Alice', contentSha256: 'sha-a', approvedSha256: 'sha-a' })],
        'character:Bob': [makeScript({ id: 'c-b', scopeKind: 'character', ownerId: 'Bob', contentSha256: 'sha-b', approvedSha256: 'sha-b' })],
    };
    /** @type {Map<string, { liveContext: any; mirrorCalls: Array<{ patch: any; opts: any }> }>} */
    const mounted = new Map();
    const bridge = /** @type {any} */ ({
        async listScopeScripts(scope, ownerId) {
            return (store[`${scope}:${ownerId}`] || []).map((s) => ({ ...s }));
        },
        emitEvent() {},
    });

    const runtime = createScopedScriptRuntime({
        container: /** @type {any} */ ({}),
        bridge,
        mountSandbox(opts) {
            const key = makeScriptKey(opts.context.scriptScopeKind, opts.context.scriptOwnerId, opts.context.scriptId);
            const rec = { liveContext: opts.context, mirrorCalls: [{ patch: opts.initialMirror, opts: undefined }] };
            mounted.set(key, rec);
            return /** @type {any} */ ({
                iframe: {},
                updateContext(nextCtx) { rec.liveContext = nextCtx; },
                updateThemeVars() {},
                syncMirror(patch, syncOpts) { rec.mirrorCalls.push({ patch, opts: syncOpts }); },
                sendEvent() {},
                emitEvent() {},
                dispose() { mounted.delete(key); },
            });
        },
    });

    const ctxA = { characterId: 'Alice', characterName: 'Alice', stableChatId: 'chat-a', chatRef: { kind: /** @type {const} */ ('character'), characterId: 'Alice', fileName: 'a.jsonl' } };
    const ctxB = { characterId: 'Bob', characterName: 'Bob', stableChatId: 'chat-b', chatRef: { kind: /** @type {const} */ ('character'), characterId: 'Bob', fileName: 'b.jsonl' } };
    const mirrorA = projectSnapshotToMirror({ revision: 1, chat: [{ mes: 'secret from A' }], lastMessageId: 0, variables: { secretA: 'leaked' } });
    const mirrorB = projectSnapshotToMirror({ revision: 2, chat: [{ mes: 'hello B' }], lastMessageId: 0, variables: { owner: 'B' } });

    // Fast Chat B switch completes with epoch 2 BEFORE slow Chat A (epoch 1) finishes fetching!
    await runtime.syncContext(ctxB, mirrorB, { epoch: 2, resetOnSwitch: true });
    // Now slow Chat A arrives late with epoch 1 -> MUST be completely discarded!
    await runtime.syncContext(ctxA, mirrorA, { epoch: 1, resetOnSwitch: true });
    // Stale refreshMirror with epoch 1 MUST ALSO be rejected!
    assert.equal(runtime.refreshMirror({ lastMessageId: 99, chat: [{ mes: 'stale A' }] }, 1), false);

    const kGlobal = makeScriptKey('global', '', 'g-1');
    const kBob = makeScriptKey('character', 'Bob', 'c-b');
    assert.deepEqual(Array.from(mounted.keys()).sort(), [kBob, kGlobal].sort());
    assert.equal(mounted.get(kGlobal)?.liveContext.stableChatId, 'chat-b');
    assert.equal(mounted.get(kGlobal)?.liveContext.characterId, 'Bob');
    const latestGlobalMirror = mounted.get(kGlobal)?.mirrorCalls.at(-1)?.patch;
    assert.deepEqual(latestGlobalMirror.chat, [{ mes: 'hello B' }]);
    assert.deepEqual(latestGlobalMirror.variables.chat, { owner: 'B' });
    assert.equal(latestGlobalMirror.variables.chat.secretA, undefined);
    runtime.dispose();
});

test('snapshot failure (null) on chat switch resets old mirror instead of retaining stale Chat A variables', async () => {
    const store = {
        'global:': [makeScript({ id: 'g-1', scopeKind: 'global', ownerId: '', contentSha256: 'sha-g', approvedSha256: 'sha-g' })],
        'character:Alice': [],
        'character:Bob': [],
    };
    /** @type {Array<{ patch: any; opts: any }>} */
    const globalMirrorCalls = [];
    let latestContext = null;

    const runtime = createScopedScriptRuntime({
        container: /** @type {any} */ ({}),
        bridge: /** @type {any} */ ({
            async listScopeScripts(scope, ownerId) { return (store[`${scope}:${ownerId}`] || []).map((s) => ({ ...s })); },
            emitEvent() {},
        }),
        mountSandbox(opts) {
            latestContext = opts.context;
            globalMirrorCalls.push({ patch: opts.initialMirror, opts: undefined });
            return /** @type {any} */ ({
                iframe: {},
                updateContext(nextCtx) { latestContext = nextCtx; },
                updateThemeVars() {},
                syncMirror(patch, syncOpts) { globalMirrorCalls.push({ patch, opts: syncOpts }); },
                sendEvent() {},
                emitEvent() {},
                dispose() {},
            });
        },
    });

    // Load Chat A with variables & messages
    await runtime.syncContext(
        { characterId: 'Alice', characterName: 'Alice', stableChatId: 'chat-a', presetName: 'P1' },
        projectSnapshotToMirror({ revision: 3, chat: [{ mes: 'A msg' }], lastMessageId: 0, variables: { token: 'chat-a-only' }, messageVariables: { m: 1 } }),
        { epoch: 1, resetOnSwitch: true },
    );

    // Switch to Chat B (group chat without characterId) where snapshot fetch fails (`null`)
    globalMirrorCalls.length = 0;
    await runtime.syncContext(
        { stableChatId: 'group-b', chatRef: { kind: 'group', chatId: 'group-b' } },
        null,
        { epoch: 2, resetOnSwitch: true },
    );

    // Full replacement context must NOT retain stale characterId/presetName from Chat A
    assert.equal(latestContext.stableChatId, 'group-b');
    assert.equal(latestContext.characterId, undefined);
    assert.equal(latestContext.presetName, undefined);

    // First mirror push on switch MUST pass explicit empty reset mirror with `{ reset: true }`
    const resetPush = globalMirrorCalls.find((c) => c.opts?.reset === true);
    assert.ok(resetPush, 'expected syncMirror call with { reset: true } on snapshot failure switch');
    assert.deepEqual(resetPush.patch.chat, []);
    assert.equal(resetPush.patch.lastMessageId, -1);
    assert.deepEqual(resetPush.patch.variables, {});
    assert.equal(resetPush.patch.variables?.chat?.token, undefined);

    // Also verify `createEmptyResetMirror()` directly matches reset contract
    const empty = createEmptyResetMirror();
    assert.equal(empty.reset, true);
    assert.equal(empty.lastMessageId, -1);
    assert.deepEqual(empty.chat, []);
    runtime.dispose();
});

test('refreshMirror after message append updates lastMessageId and chat inside running script mirror', async () => {
    /** @type {Array<{ patch: any; opts: any }>} */
    const mirrorCalls = [];
    const runtime = createScopedScriptRuntime({
        container: /** @type {any} */ ({}),
        bridge: /** @type {any} */ ({
            async listScopeScripts(scope) {
                return scope === 'global'
                    ? [makeScript({ id: 'g-1', scopeKind: 'global', ownerId: '', contentSha256: 'sha-g', approvedSha256: 'sha-g' })]
                    : [];
            },
            emitEvent() {},
        }),
        mountSandbox(opts) {
            mirrorCalls.push({ patch: opts.initialMirror, opts: undefined });
            return /** @type {any} */ ({
                iframe: {},
                updateContext() {},
                updateThemeVars() {},
                syncMirror(patch, syncOpts) { mirrorCalls.push({ patch, opts: syncOpts }); },
                sendEvent() {},
                emitEvent() {},
                dispose() {},
            });
        },
    });

    await runtime.syncContext(
        { characterId: 'Alice', stableChatId: 'chat-1' },
        projectSnapshotToMirror({ revision: 1, chat: [{ mes: 'hi' }], lastMessageId: 0, variables: { step: 1 } }),
        { epoch: 1, resetOnSwitch: true },
    );
    assert.equal(mirrorCalls[0].patch.lastMessageId, 0);

    // Message appended -> refreshMirror updates lastMessageId, chat, and messageVariables immediately!
    const refreshed = runtime.refreshMirror(
        projectSnapshotToMirror({
            revision: 2,
            chat: [{ mes: 'hi' }, { mes: 'hello back' }],
            lastMessageId: 1,
            variables: { step: 2 },
            messageVariables: { hp: 80 },
            latestMessageVariables: { hp: 80 },
        }),
        1,
    );
    assert.equal(refreshed, true);
    const latest = mirrorCalls.at(-1)?.patch;
    assert.equal(latest.lastMessageId, 1);
    assert.equal(latest.chat.length, 2);
    assert.deepEqual(latest.latestMessageVariables, { hp: 80 });
    assert.deepEqual(latest.variables.latestMessage, { hp: 80 });
    runtime.dispose();
});

test('reconcileScope and revokeScriptApproval immediately destroy deleted, digest-changed, or revoked script iframes', async () => {
    /** @type {Record<string, any[]>} */
    const store = {
        'global:': [],
        'preset:': [],
        'character:Alice': [
            makeScript({ id: 's-keep', scopeKind: 'character', ownerId: 'Alice', contentSha256: 'sha-keep-v1', approvedSha256: 'sha-keep-v1' }),
            makeScript({ id: 's-revoke', scopeKind: 'character', ownerId: 'Alice', contentSha256: 'sha-rev-v1', approvedSha256: 'sha-rev-v1' }),
            makeScript({ id: 's-delete', scopeKind: 'character', ownerId: 'Alice', contentSha256: 'sha-del-v1', approvedSha256: 'sha-del-v1' }),
        ],
    };
    /** @type {Set<(evt: { scope: string; ownerId: string }) => void>} */
    const scopeListeners = new Set();
    const mounted = new Map();
    const disposedKeys = [];

    const bridge = /** @type {any} */ ({
        async listScopeScripts(scope, ownerId) {
            return (store[`${scope}:${ownerId}`] || []).map((s) => ({ ...s }));
        },
        async revokeScriptApproval({ scope, ownerId, id }) {
            const hit = (store[`${scope}:${ownerId}`] || []).find((s) => s.id === id);
            if (hit) hit.approvedSha256 = null;
            return hit;
        },
        onScriptScopeChanged(fn) {
            scopeListeners.add(fn);
            return () => scopeListeners.delete(fn);
        },
        emitEvent() {},
    });

    const runtime = createScopedScriptRuntime({
        container: /** @type {any} */ ({}),
        bridge,
        mountSandbox(opts) {
            const key = makeScriptKey(opts.context.scriptScopeKind, opts.context.scriptOwnerId, opts.context.scriptId);
            const handle = /** @type {any} */ ({
                iframe: {},
                updateContext() {},
                updateThemeVars() {},
                syncMirror() {},
                sendEvent() {},
                emitEvent() {},
                dispose() { mounted.delete(key); disposedKeys.push(key); },
            });
            mounted.set(key, handle);
            return handle;
        },
    });

    const kKeep = makeScriptKey('character', 'Alice', 's-keep');
    const kRevoke = makeScriptKey('character', 'Alice', 's-revoke');
    const kDelete = makeScriptKey('character', 'Alice', 's-delete');

    await runtime.syncContext({ characterId: 'Alice', characterName: 'Alice', stableChatId: 'c1' });
    assert.deepEqual(Array.from(mounted.keys()).sort(), [kDelete, kKeep, kRevoke].sort());

    // 1. revokeScriptApproval immediately destroys s-revoke iframe
    disposedKeys.length = 0;
    await runtime.revokeScriptApproval({ scope: 'character', ownerId: 'Alice', id: 's-revoke' });
    assert.deepEqual(disposedKeys, [kRevoke]);
    assert.equal(mounted.has(kRevoke), false);

    // 2. Digest change on s-keep + deletion of s-delete via onScriptScopeChanged -> both immediately torn down!
    disposedKeys.length = 0;
    store['character:Alice'] = [
        makeScript({ id: 's-keep', scopeKind: 'character', ownerId: 'Alice', contentSha256: 'sha-keep-v2', approvedSha256: 'sha-keep-v1' }),
    ];
    for (const fn of scopeListeners) fn({ scope: 'character', ownerId: 'Alice' });
    await runtime.reconcileScope('character', 'Alice');
    assert.ok(disposedKeys.includes(kDelete));
    assert.ok(disposedKeys.includes(kKeep));
    assert.equal(mounted.size, 0);
    assert.equal(runtime.getSnapshot().pendingApprovals.length, 1);
    assert.equal(runtime.getSnapshot().pendingApprovals[0].id, 's-keep');

    runtime.dispose();
});

test('makeScriptKey is unambiguous with colons and buildAllEnabledButtonsMap preserves colliding bare script IDs', async () => {
    // Delimiter collision resistance: colon inside ownerId vs id must NEVER collide!
    assert.notEqual(
        makeScriptKey('preset', 'A:B', 'C'),
        makeScriptKey('preset', 'A', 'B:C'),
    );

    const store = {
        'global:': [makeScript({
            id: 'dup-id',
            scopeKind: 'global',
            ownerId: '',
            contentSha256: 'sha-g',
            approvedSha256: 'sha-g',
            buttons: [{ name: 'GlobalAction', visible: true }],
        })],
        'preset:P1': [makeScript({
            id: 'unique-id',
            scopeKind: 'preset',
            ownerId: 'P1',
            contentSha256: 'sha-p',
            approvedSha256: 'sha-p',
            buttons: [{ name: 'PresetAction', visible: true }],
        })],
        'character:Alice': [makeScript({
            id: 'dup-id',
            scopeKind: 'character',
            ownerId: 'Alice',
            contentSha256: 'sha-c',
            approvedSha256: 'sha-c',
            buttons: [{ name: 'CharAction', visible: true }],
        })],
    };

    /** @type {Record<string, any>} */
    let capturedAllButtons = {};
    const runtime = createScopedScriptRuntime({
        container: /** @type {any} */ ({}),
        bridge: /** @type {any} */ ({
            async listScopeScripts(scope, ownerId) { return (store[`${scope}:${ownerId}`] || []).map((s) => ({ ...s })); },
            emitEvent() {},
        }),
        mountSandbox(opts) {
            if (opts.initialMirror?.scriptMeta?.allEnabledButtons) {
                capturedAllButtons = opts.initialMirror.scriptMeta.allEnabledButtons;
            }
            return /** @type {any} */ ({
                iframe: {},
                updateContext() {},
                updateThemeVars() {},
                syncMirror(patch) {
                    if (patch?.scriptMeta?.allEnabledButtons) capturedAllButtons = patch.scriptMeta.allEnabledButtons;
                },
                sendEvent() {},
                emitEvent() {},
                dispose() {},
            });
        },
    });

    await runtime.syncContext({ presetName: 'P1', characterId: 'Alice', characterName: 'Alice', stableChatId: 'c1' });
    const kGlobalDup = makeScriptKey('global', '', 'dup-id');
    const kCharDup = makeScriptKey('character', 'Alice', 'dup-id');
    const kPresetUnique = makeScriptKey('preset', 'P1', 'unique-id');

    // Both colliding scopes are preserved under unambiguous composite keys!
    assert.deepEqual(capturedAllButtons[kGlobalDup], [{ name: 'GlobalAction', visible: true }]);
    assert.deepEqual(capturedAllButtons[kCharDup], [{ name: 'CharAction', visible: true }]);
    assert.equal(Object.prototype.hasOwnProperty.call(capturedAllButtons, 'dup-id'), false);

    // Unique bare id still gets convenience alias alongside composite key!
    assert.deepEqual(capturedAllButtons[kPresetUnique], [{ name: 'PresetAction', visible: true }]);
    assert.deepEqual(capturedAllButtons['unique-id'], [{ name: 'PresetAction', visible: true }]);

    runtime.dispose();
});

test('P0-R3-01: slow in-flight syncContext resolving AFTER revokeScriptApproval never resurrects revoked script', async () => {
    /** @type {Record<string, any[]>} */
    const store = {
        'global:': [makeScript({
            id: 'g-keep',
            scopeKind: 'global',
            ownerId: '',
            contentSha256: 'sha-g',
            approvedSha256: 'sha-g',
        })],
        'preset:': [],
        'character:Alice': [makeScript({
            id: 'c-rev',
            scopeKind: 'character',
            ownerId: 'Alice',
            contentSha256: 'sha-rev',
            approvedSha256: 'sha-rev',
        })],
    };

    let delayNextCharRead = false;
    const slowSyncGate = Promise.withResolvers();
    const slowSyncStarted = Promise.withResolvers();
    let charMounts = 0;
    const liveKeys = new Set();

    const bridge = /** @type {any} */ ({
        async listScopeScripts(scope, ownerId) {
            const snapshot = (store[`${scope}:${ownerId}`] || []).map((s) => ({ ...s }));
            if (scope === 'character' && ownerId === 'Alice' && delayNextCharRead) {
                delayNextCharRead = false;
                slowSyncStarted.resolve();
                await slowSyncGate.promise;
                // Intentionally return the stale pre-revoke approved snapshot!
                return snapshot;
            }
            return snapshot;
        },
        async revokeScriptApproval({ scope, ownerId, id }) {
            const hit = (store[`${scope}:${ownerId}`] || []).find((s) => s.id === id);
            if (hit) hit.approvedSha256 = null;
            return hit;
        },
        emitEvent() {},
    });

    const runtime = createScopedScriptRuntime({
        container: /** @type {any} */ ({}),
        bridge,
        mountSandbox(opts) {
            const key = makeScriptKey(opts.context.scriptScopeKind, opts.context.scriptOwnerId, opts.context.scriptId);
            if (opts.context.scriptId === 'c-rev') charMounts += 1;
            liveKeys.add(key);
            return /** @type {any} */ ({
                iframe: {},
                updateContext() {},
                updateThemeVars() {},
                syncMirror() {},
                sendEvent() {},
                emitEvent() {},
                dispose() { liveKeys.delete(key); },
            });
        },
    });

    const kCharRev = makeScriptKey('character', 'Alice', 'c-rev');
    const kGlobalKeep = makeScriptKey('global', '', 'g-keep');

    // 1. Mount approved script initially.
    await runtime.syncContext({ characterId: 'Alice', characterName: 'Alice', stableChatId: 'chat-1' }, null, { epoch: 1 });
    assert.equal(charMounts, 1);
    assert.equal(liveKeys.has(kCharRev), true);

    // 2. Start a slow syncContext whose backend read captures the OLD approved record.
    delayNextCharRead = true;
    const slowSyncPromise = runtime.syncContext({ characterId: 'Alice', characterName: 'Alice', stableChatId: 'chat-1' }, null, { epoch: 1 });
    await slowSyncStarted.promise;

    // 3. While slow syncContext is in flight, revoke approval -> destroys iframe immediately.
    await runtime.revokeScriptApproval({ scope: 'character', ownerId: 'Alice', id: 'c-rev' });
    assert.equal(liveKeys.has(kCharRev), false);
    assert.equal(liveKeys.has(kGlobalKeep), true);

    // 4. Slow syncContext now resolves with the stale pre-revoke approved record -> MUST NOT resurrect!
    slowSyncGate.resolve();
    await slowSyncPromise;

    assert.equal(charMounts, 1, 'revoked script must never be remounted by stale syncContext');
    assert.equal(liveKeys.has(kCharRev), false, 'revoked script must stay unmounted');
    assert.equal(liveKeys.has(kGlobalKeep), true, 'unrelated global script must remain mounted');
    assert.ok(runtime.getSnapshot().pendingApprovals.some((s) => s.id === 'c-rev'));

    runtime.dispose();
});

test('P0-R3-01b: slow in-flight reconcileScope resolving AFTER revokeScriptApproval never resurrects revoked script', async () => {
    /** @type {Record<string, any[]>} */
    const store = {
        'global:': [],
        'preset:': [],
        'character:Alice': [makeScript({
            id: 'c-rev',
            scopeKind: 'character',
            ownerId: 'Alice',
            contentSha256: 'sha-rev',
            approvedSha256: 'sha-rev',
        })],
    };

    let delayNextRead = false;
    const slowReconcileGate = Promise.withResolvers();
    const slowReconcileStarted = Promise.withResolvers();
    const revokeIpcGate = Promise.withResolvers();
    let mounts = 0;
    const liveKeys = new Set();

    const bridge = /** @type {any} */ ({
        async listScopeScripts(scope, ownerId) {
            const snapshot = (store[`${scope}:${ownerId}`] || []).map((s) => ({ ...s }));
            if (scope === 'character' && ownerId === 'Alice' && delayNextRead) {
                delayNextRead = false;
                slowReconcileStarted.resolve();
                await slowReconcileGate.promise;
                return snapshot;
            }
            return snapshot;
        },
        async revokeScriptApproval({ scope, ownerId, id }) {
            await revokeIpcGate.promise;
            const hit = (store[`${scope}:${ownerId}`] || []).find((s) => s.id === id);
            if (hit) hit.approvedSha256 = null;
            return hit;
        },
        emitEvent() {},
    });

    const runtime = createScopedScriptRuntime({
        container: /** @type {any} */ ({}),
        bridge,
        mountSandbox(opts) {
            const key = makeScriptKey(opts.context.scriptScopeKind, opts.context.scriptOwnerId, opts.context.scriptId);
            mounts += 1;
            liveKeys.add(key);
            return /** @type {any} */ ({
                iframe: {},
                updateContext() {},
                updateThemeVars() {},
                syncMirror() {},
                sendEvent() {},
                emitEvent() {},
                dispose() { liveKeys.delete(key); },
            });
        },
    });

    const kCharRev = makeScriptKey('character', 'Alice', 'c-rev');
    await runtime.syncContext({ characterId: 'Alice', characterName: 'Alice', stableChatId: 'chat-1' }, null, { epoch: 1 });
    assert.equal(mounts, 1);
    assert.equal(liveKeys.size, 1);

    // Start slow reconcileScope holding stale approved record.
    delayNextRead = true;
    const slowReconcilePromise = runtime.reconcileScope('character', 'Alice');
    await slowReconcileStarted.promise;

    // Trigger revokeScriptApproval -> live iframe MUST tear down synchronously BEFORE IPC completes!
    const revokePromise = runtime.revokeScriptApproval({ scope: 'character', ownerId: 'Alice', id: 'c-rev' });
    assert.equal(liveKeys.has(kCharRev), false, 'iframe must be torn down immediately before revoke IPC finishes');

    // Stale reconcileScope resolves while revoke IPC is still in flight -> MUST be discarded!
    slowReconcileGate.resolve();
    await slowReconcilePromise;
    assert.equal(mounts, 1);
    assert.equal(liveKeys.size, 0);

    // Finish revoke IPC -> script stays unmounted.
    revokeIpcGate.resolve();
    await revokePromise;
    assert.equal(mounts, 1);
    assert.equal(liveKeys.size, 0);

    runtime.dispose();
});

test('P1-R3-02: refreshMirror and chat switch update real Prelude SillyTavern.getContext() and clear stale fields on switch', async () => {
    /** @type {Map<string, { sandbox: any; hostPort: any }>} */
    const liveVms = new Map();
    const flushMicrotasks = () => new Promise((resolve) => setTimeout(resolve, 0));

    function mountRealPreludeVm(opts) {
        const nonce = `nonce-${Math.random().toString(16).slice(2)}`;
        const windowListeners = new Map();
        const p1 = {
            onmessage: null,
            start() {},
            postMessage(msg) { queueMicrotask(() => { p2.onmessage?.({ data: structuredClone(msg) }); }); },
        };
        const p2 = {
            onmessage: null,
            start() {},
            postMessage() {},
        };
        const sandboxGlobal = {
            console, setTimeout, clearTimeout, queueMicrotask, Promise, URL, TextEncoder, TextDecoder,
            Math, Date, JSON, Map, Set, WeakMap, Proxy, Reflect, Object, Array, Error, TypeError, RangeError,
            RegExp, Number, String, Boolean, Symbol, parseInt, parseFloat, isNaN, isFinite,
            encodeURIComponent, decodeURIComponent,
            parent: {
                postMessage(msg) {
                    if (msg && msg.type === 'tt-th:ready' && msg.nonce === nonce) {
                        for (const fn of (windowListeners.get('message') || []).slice()) {
                            fn({ data: { type: 'tt-th:port', nonce }, ports: [p2] });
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
                initialContext: opts.initialContext || {},
                initialMirror: opts.initialMirror || null,
                scopeContext: buildScopeContext(opts.context || {}),
                iframeName: opts.iframeName || 'tt-script-vm',
                contextEpoch: typeof opts.contextEpoch === 'number' ? opts.contextEpoch : 0,
            }),
            ctx,
        );

        let transportSeq = 0;
        const key = makeScriptKey(opts.context.scriptScopeKind, opts.context.scriptOwnerId, opts.context.scriptId);
        liveVms.set(key, { sandbox: sandboxGlobal, hostPort: p1 });

        return /** @type {any} */ ({
            iframe: {},
            updateContext(nextCtx, updateOpts) {
                p1.postMessage({
                    type: 'context_identity_sync',
                    replace: true,
                    scopeContext: buildScopeContext(nextCtx),
                    ...(typeof updateOpts?.contextEpoch === 'number' ? { contextEpoch: updateOpts.contextEpoch } : {}),
                });
            },
            updateThemeVars() {},
            syncMirror(mirrorPatch, syncOpts) {
                transportSeq += 1;
                const optsObj = syncOpts && typeof syncOpts === 'object' ? syncOpts : {};
                const dataRevision = typeof syncOpts === 'number'
                    ? syncOpts
                    : (typeof optsObj.dataRevision === 'number'
                        ? optsObj.dataRevision
                        : (typeof optsObj.revision === 'number'
                            ? optsObj.revision
                            : (typeof mirrorPatch?.revision === 'number' ? mirrorPatch.revision : undefined)));
                p1.postMessage({
                    type: 'mirror_sync',
                    transportSeq,
                    mirror: mirrorPatch,
                    ...(optsObj.reset ? { reset: true } : {}),
                    ...(typeof dataRevision === 'number' ? { dataRevision } : {}),
                    ...(typeof optsObj.contextEpoch === 'number' ? { contextEpoch: optsObj.contextEpoch } : {}),
                });
            },
            sendEvent(eventType, args = []) { p1.postMessage({ type: 'event', eventType, args }); },
            emitEvent(eventType, args = []) { p1.postMessage({ type: 'event', eventType, args }); },
            dispose() { liveVms.delete(key); },
        });
    }

    const runtime = createScopedScriptRuntime({
        container: /** @type {any} */ ({}),
        bridge: /** @type {any} */ ({
            async listScopeScripts(scope) {
                return scope === 'global'
                    ? [makeScript({ id: 'g-prelude', scopeKind: 'global', ownerId: '', contentSha256: 'sha-gp', approvedSha256: 'sha-gp' })]
                    : [];
            },
            emitEvent() {},
        }),
        mountSandbox: mountRealPreludeVm,
    });

    const kGlobal = makeScriptKey('global', '', 'g-prelude');

    // 1. Hydrate Chat A into real Prelude sandbox.
    const ctxA = {
        characterId: 'Alice',
        characterName: 'Alice',
        userName: 'Traveler',
        presetName: 'PresetA',
        stableChatId: 'chat-a',
        characterRegexesEnabled: true,
        contextEpoch: 1,
        chatRef: { kind: /** @type {const} */ ('character'), characterId: 'Alice', fileName: 'a.jsonl' },
    };
    const mirrorA1 = projectSnapshotToMirror({
        revision: 1,
        chat: [{ mes: 'hello from A' }],
        chatId: 'chat-a',
        chatMetadata: { secretNote: 'only-in-a' },
        characterId: 0,
        characterStorageId: 'Alice',
        characters: [{ name: 'Alice', avatar: 'Alice.png' }],
        name1: 'Traveler',
        name2: 'Alice',
        presetName: 'PresetA',
        characterRegexesEnabled: true,
        lastMessageId: 0,
        latestSwipeId: 0,
        variables: { secretA: 123 },
        messageVariables: { hp: 10 },
        latestMessageVariables: { hp: 10 },
    }, { contextEpoch: 1 });

    await runtime.syncContext(ctxA, mirrorA1, { epoch: 1, resetOnSwitch: true });
    await flushMicrotasks();

    const sandbox = liveVms.get(kGlobal)?.sandbox;
    assert.ok(sandbox, 'expected real prelude VM to be mounted');
    assert.equal(sandbox.SillyTavern.getContext().chat.length, 1);
    assert.equal(sandbox.SillyTavern.getContext().chat[0].mes, 'hello from A');
    assert.equal(sandbox.SillyTavern.getContext().chatId, 'chat-a');
    assert.equal(sandbox.SillyTavern.getContext().chatMetadata.secretNote, 'only-in-a');
    assert.equal(sandbox.SillyTavern.getContext().name2, 'Alice');
    assert.equal(sandbox.TavernHelper.isCharacterTavernRegexesEnabled(), true);

    // 2. Append message via refreshMirror -> SillyTavern.getContext().chat MUST update live!
    const mirrorA2 = projectSnapshotToMirror({
        revision: 2,
        chat: [{ mes: 'hello from A' }, { mes: 'appended reply' }],
        chatId: 'chat-a',
        chatMetadata: { secretNote: 'only-in-a' },
        characterId: 0,
        characterStorageId: 'Alice',
        characters: [{ name: 'Alice', avatar: 'Alice.png' }],
        name1: 'Traveler',
        name2: 'Alice',
        presetName: 'PresetA',
        characterRegexesEnabled: false,
        lastMessageId: 1,
        latestSwipeId: 0,
        variables: { secretA: 124 },
        messageVariables: { hp: 9 },
        latestMessageVariables: { hp: 9 },
    }, { contextEpoch: 1 });
    assert.equal(runtime.refreshMirror(mirrorA2, 1), true);
    await flushMicrotasks();

    assert.equal(sandbox.SillyTavern.getContext().chat.length, 2);
    assert.equal(sandbox.SillyTavern.getContext().chat[1].mes, 'appended reply');
    assert.equal(sandbox.TavernHelper.getLastMessageId(), 1);
    assert.equal(sandbox.TavernHelper.isCharacterTavernRegexesEnabled(), false);

    // 3. Switch to Chat B with empty reset mirror (e.g. snapshot null/reset) -> chatId, chatMetadata, name2, chat MUST clear!
    const ctxB = {
        stableChatId: 'group-b',
        contextEpoch: 2,
        chatRef: { kind: /** @type {const} */ ('group'), chatId: 'group-b' },
    };
    await runtime.syncContext(ctxB, createEmptyResetMirror(2), { epoch: 2, resetOnSwitch: true });
    await flushMicrotasks();

    const clearedCtx = sandbox.SillyTavern.getContext();
    assert.equal(clearedCtx.chat.length, 0);
    assert.equal(clearedCtx.chatId, '');
    assert.equal(clearedCtx.chatMetadata.secretNote, undefined);
    assert.equal(clearedCtx.name2, '');
    assert.equal(clearedCtx.characterId, null);
    assert.equal(clearedCtx.variables.secretA, undefined);

    // 4. Stale refreshMirror from epoch 1 MUST be rejected and never resurrect Chat A state!
    assert.equal(runtime.refreshMirror(mirrorA2, 1), false);
    await flushMicrotasks();
    assert.equal(sandbox.SillyTavern.getContext().chat.length, 0);
    assert.equal(sandbox.SillyTavern.getContext().chatId, '');
    assert.equal(sandbox.SillyTavern.getContext().name2, '');

    runtime.dispose();
});

test('P1-R4-05 & P1-R4-09: same-chat syncContext preserves sync lastMessageId in Prelude and revokeScriptApproval aborts queued RPCs immediately', async () => {
    const { mountTavernHelperSandbox } = await import('../src/tauri/main/services/tavern-helper/sandbox-host-controller.js');
    const prevDoc = globalThis.document;
    const prevWin = globalThis.window;
    const prevMC = globalThis.MessageChannel;
    const winListeners = new Map();
    const hostPorts = [];
    try {
        globalThis.window = /** @type {any} */ ({
            addEventListener(type, fn) { const l = winListeners.get(type) || []; l.push(fn); winListeners.set(type, l); },
            removeEventListener(type, fn) { const l = winListeners.get(type) || []; const i = l.indexOf(fn); if (i !== -1) l.splice(i, 1); },
        });
        globalThis.document = /** @type {any} */ ({
            createElement() {
                const attrs = {};
                return {
                    style: {}, attrs, srcdoc: '',
                    contentWindow: { postMessage() {} },
                    setAttribute(k, v) { attrs[k] = v; },
                    removeAttribute(k) { delete attrs[k]; },
                    remove() {},
                };
            },
        });
        globalThis.MessageChannel = /** @type {any} */ (class {
            constructor() {
                this.port1 = { onmessage: null, start() {}, close() {}, postMessage() {} };
                this.port2 = {};
                hostPorts.push(this.port1);
            }
        });

        let releaseBlockingWrite;
        const executedWrites = [];
        const store = {
            'global:': [],
            'preset:': [],
            'character:Alice': [makeScript({ id: 'c-abort', scopeKind: 'character', ownerId: 'Alice', contentSha256: 'sha-1', approvedSha256: 'sha-1' })],
        };
        const bridge = /** @type {any} */ ({
            async listScopeScripts(scope, ownerId) { return (store[`${scope}:${ownerId}`] || []).map((s) => ({ ...s })); },
            async revokeScriptApproval({ scope, ownerId, id }) {
                const hit = (store[`${scope}:${ownerId}`] || []).find((s) => s.id === id);
                if (hit) hit.approvedSha256 = null;
                return hit;
            },
            async replaceVariables(_ctx, vars, opt) {
                executedWrites.push(vars);
                if (executedWrites.length === 1) await new Promise((r) => { releaseBlockingWrite = r; });
                return { scope: opt?.scope ?? 'global', variables: vars, revision: 2 };
            },
            emitEvent() {},
        });

        let mountedIframe = null;
        const runtime = createScopedScriptRuntime({
            container: /** @type {any} */ ({ append() {}, prepend() {} }),
            bridge,
            mountSandbox(opts) {
                const h = mountTavernHelperSandbox(opts);
                mountedIframe = h.iframe;
                return /** @type {any} */ (h);
            },
        });

        await runtime.syncContext({ characterId: 'Alice', characterName: 'Alice', stableChatId: 'chat-1' }, null, { epoch: 1 });
        const nonceMatch = /"nonce":"([^"]+)"/.exec(mountedIframe.srcdoc);
        assert.ok(nonceMatch);
        for (const fn of (winListeners.get('message') || []).slice()) {
            fn({ source: mountedIframe.contentWindow, data: { type: 'tt-th:ready', nonce: nonceMatch[1] } });
        }
        const port = hostPorts[hostPorts.length - 1];

        // Queue blocking RPC #1 and follow-up RPC #2, then immediately revoke script approval!
        port.onmessage({ data: { type: 'rpc', id: 1, method: 'replaceVariables', params: { variables: { n: 1 }, option: { scope: 'global' } }, orderedWrite: true, contextEpoch: 1 } });
        port.onmessage({ data: { type: 'rpc', id: 2, method: 'replaceVariables', params: { variables: { n: 2 }, option: { scope: 'global' } }, orderedWrite: true, contextEpoch: 1 } });
        await new Promise((r) => setTimeout(r, 10));

        await runtime.revokeScriptApproval({ scope: 'character', ownerId: 'Alice', id: 'c-abort' });
        releaseBlockingWrite();
        await new Promise((r) => setTimeout(r, 20));

        assert.deepEqual(executedWrites, [{ n: 1 }], 'revoking script approval must immediately abort queued RPC #2');
        runtime.dispose();
    } finally {
        globalThis.document = prevDoc;
        globalThis.window = prevWin;
        globalThis.MessageChannel = prevMC;
    }

    // Same-chat syncContext identity refresh preserves synchronous getLastMessageId() in Prelude
    const nonce = 'nonce-same-chat';
    const wl = new Map();
    const p1 = { onmessage: null, start() {}, postMessage(msg) { queueMicrotask(() => p2.onmessage?.({ data: structuredClone(msg) })); } };
    const p2 = { onmessage: null, start() {}, postMessage() {} };
    const sg = {
        console, setTimeout, clearTimeout, queueMicrotask, Promise, URL, TextEncoder, TextDecoder,
        Math, Date, JSON, Map, Set, WeakMap, Proxy, Reflect, Object, Array, Error, TypeError, RangeError,
        RegExp, Number, String, Boolean, Symbol, parseInt, parseFloat, isNaN, isFinite,
        encodeURIComponent, decodeURIComponent,
        parent: { postMessage(m) { if (m?.type === 'tt-th:ready') for (const f of (wl.get('message') || [])) f({ data: { type: 'tt-th:port', nonce }, ports: [p2] }); } },
        addEventListener(t, f) { const l = wl.get(t) || []; l.push(f); wl.set(t, l); },
        removeEventListener(t, f) { const l = wl.get(t) || []; const i = l.indexOf(f); if (i !== -1) l.splice(i, 1); },
    };
    sg.window = sg; sg.globalThis = sg;
    const vctx = vm.createContext(sg);
    vm.runInContext(buildOfflineLibsSource(), vctx);
    vm.runInContext(buildTavernHelperPreludeSource({
        sessionNonce: nonce,
        scopeContext: buildScopeContext({ stableChatId: 'chat-keep', presetName: 'P1', lastMessageId: 4 }),
        initialMirror: { revision: 1, chatKey: 'chat-keep', lastMessageId: 4, variables: { chat: { ok: true } } },
        contextEpoch: 1,
    }), vctx);
    assert.equal(sg.TavernHelper.getLastMessageId(), 4);
    p1.postMessage({ type: 'context_identity_sync', replace: true, contextEpoch: 1, scopeContext: buildScopeContext({ stableChatId: 'chat-keep', presetName: 'P2' }) });
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(sg.TavernHelper.getLastMessageId(), 4, 'same-chat identity refresh without lastMessageId must preserve sync lastMessageId');
});

test('P1-R5-01: syncContext chat switch without epoch or with repeated epoch advances epoch and rejects queued writes from previous chat', async () => {
    const { mountTavernHelperSandbox } = await import('../src/tauri/main/services/tavern-helper/sandbox-host-controller.js');
    const prevDoc = globalThis.document;
    const prevWin = globalThis.window;
    const prevMC = globalThis.MessageChannel;
    const winListeners = new Map();
    const hostPorts = [];
    try {
        globalThis.window = /** @type {any} */ ({
            addEventListener(type, fn) { const l = winListeners.get(type) || []; l.push(fn); winListeners.set(type, l); },
            removeEventListener(type, fn) { const l = winListeners.get(type) || []; const i = l.indexOf(fn); if (i !== -1) l.splice(i, 1); },
        });
        globalThis.document = /** @type {any} */ ({
            createElement() {
                const attrs = {};
                return {
                    style: {}, attrs, srcdoc: '',
                    contentWindow: { postMessage() {} },
                    setAttribute(k, v) { attrs[k] = v; },
                    removeAttribute(k) { delete attrs[k]; },
                    remove() {},
                };
            },
        });
        globalThis.MessageChannel = /** @type {any} */ (class {
            constructor() {
                const sent = [];
                this.port1 = { onmessage: null, start() {}, close() {}, sent, postMessage(m) { sent.push(m); } };
                this.port2 = {};
                hostPorts.push(this.port1);
            }
        });

        let releaseBlocker;
        const executed = [];
        const bridge = /** @type {any} */ ({
            async listScopeScripts(scope) {
                return scope === 'global'
                    ? [makeScript({ id: 'g-epoch', scopeKind: 'global', ownerId: '', contentSha256: 'sha-ge', approvedSha256: 'sha-ge' })]
                    : [];
            },
            async replaceVariables(ctx, vars) {
                executed.push({ method: 'replaceVariables', chat: ctx.stableChatId });
                await new Promise((r) => { releaseBlocker = r; });
                return { scope: 'chat', variables: vars, revision: 2 };
            },
            async saveChat(ctx) { executed.push({ method: 'saveChat', chat: ctx.stableChatId }); },
            emitEvent() {},
        });

        let mountedIframe = null;
        const observedEpochs = [];
        const runtime = createScopedScriptRuntime({
            container: /** @type {any} */ ({ append() {}, prepend() {} }),
            bridge,
            mountSandbox(opts) {
                const h = mountTavernHelperSandbox(opts);
                mountedIframe = h.iframe;
                const origUpdate = h.updateContext;
                h.updateContext = (nextCtx, updateOpts) => {
                    observedEpochs.push(updateOpts?.contextEpoch);
                    return origUpdate(nextCtx, updateOpts);
                };
                return /** @type {any} */ (h);
            },
        });

        // 1. Initial mount at Chat A (explicit epoch 1)
        await runtime.syncContext({ characterId: 'Alice', stableChatId: 'chat-A' }, null, { epoch: 1 });
        const nonceMatch = /"nonce":"([^"]+)"/.exec(mountedIframe.srcdoc);
        assert.ok(nonceMatch);
        for (const fn of (winListeners.get('message') || []).slice()) {
            fn({ source: mountedIframe.contentWindow, data: { type: 'tt-th:ready', nonce: nonceMatch[1] } });
        }
        const port = hostPorts[hostPorts.length - 1];

        // 2. Enqueue blocking write + saveChat on Chat A at epoch 1, then switch to Chat B REPEATING epoch: 1
        port.onmessage({ data: { type: 'rpc', id: 1, method: 'replaceVariables', params: { variables: { a: 1 }, option: { scope: 'chat' } }, orderedWrite: true, contextEpoch: 1 } });
        port.onmessage({ data: { type: 'rpc', id: 2, method: 'saveChat', params: {}, orderedWrite: true, contextEpoch: 1 } });
        await new Promise((r) => setTimeout(r, 10));

        await runtime.syncContext({ characterId: 'Bob', stableChatId: 'chat-B' }, null, { epoch: 1 });
        releaseBlocker();
        await new Promise((r) => setTimeout(r, 20));

        const res2 = port.sent.find((m) => m.type === 'rpc_res' && m.id === 2);
        assert.equal(res2?.ok, false, 'queued saveChat from Chat A must be rejected after repeated-epoch switch to Chat B');
        assert.match(res2?.error ?? '', /Stale or unversioned sandbox write rejected after context switch/);
        assert.deepEqual(executed, [{ method: 'replaceVariables', chat: 'chat-A' }]);
        assert.equal(observedEpochs.at(-1), 2, 'repeated-epoch chat switch must advance epoch from 1 to 2');

        // 3. Enqueue blocking write + saveChat on Chat B at epoch 2, then switch to Chat C OMITTING epoch completely
        executed.length = 0;
        port.onmessage({ data: { type: 'rpc', id: 3, method: 'replaceVariables', params: { variables: { b: 1 }, option: { scope: 'chat' } }, orderedWrite: true, contextEpoch: 2 } });
        port.onmessage({ data: { type: 'rpc', id: 4, method: 'saveChat', params: {}, orderedWrite: true, contextEpoch: 2 } });
        await new Promise((r) => setTimeout(r, 10));

        await runtime.syncContext({ characterId: 'Carol', stableChatId: 'chat-C' });
        releaseBlocker();
        await new Promise((r) => setTimeout(r, 20));

        const res4 = port.sent.find((m) => m.type === 'rpc_res' && m.id === 4);
        assert.equal(res4?.ok, false, 'queued saveChat from Chat B must be rejected after omitted-epoch switch to Chat C');
        assert.match(res4?.error ?? '', /Stale or unversioned sandbox write rejected after context switch/);
        assert.deepEqual(executed, [{ method: 'replaceVariables', chat: 'chat-B' }]);
        assert.equal(observedEpochs.at(-1), 3, 'omitted-epoch chat switch must advance epoch from 2 to 3');

        runtime.dispose();
    } finally {
        globalThis.document = prevDoc;
        globalThis.window = prevWin;
        globalThis.MessageChannel = prevMC;
    }
});

test('P1-R6-01A: same-epoch messageId and swipeId switches keep Runtime and Controller epochs aligned so refreshMirror succeeds', async () => {
    const { mountTavernHelperSandbox } = await import('../src/tauri/main/services/tavern-helper/sandbox-host-controller.js');
    const prevDoc = globalThis.document;
    const prevWin = globalThis.window;
    const prevMC = globalThis.MessageChannel;
    const winListeners = new Map();
    const vmPorts = [];
    const mountedVms = [];
    const sentLogs = [];
    const flush = () => new Promise((r) => setTimeout(r, 10));

    function bootVmFromSrcdoc(srcdoc) {
        const nonceMatch = /"nonce":"([^"]+)"/.exec(srcdoc);
        assert.ok(nonceMatch, 'srcdoc must contain nonce');
        const cfgMatch = /const CFG = (\{[\s\S]*?\});\n/.exec(srcdoc);
        assert.ok(cfgMatch, 'srcdoc must contain CFG');
        const cfg = JSON.parse(cfgMatch[1]);
        const wl = new Map();
        let vmPort = null;
        const sg = {
            console, setTimeout, clearTimeout, queueMicrotask, Promise, URL, TextEncoder, TextDecoder,
            Math, Date, JSON, Map, Set, WeakMap, Proxy, Reflect, Object, Array, Error, TypeError, RangeError,
            RegExp, Number, String, Boolean, Symbol, parseInt, parseFloat, isNaN, isFinite,
            encodeURIComponent, decodeURIComponent,
            parent: { postMessage() {} },
            addEventListener(t, f) { const l = wl.get(t) || []; l.push(f); wl.set(t, l); },
            removeEventListener(t, f) { const l = wl.get(t) || []; const i = l.indexOf(f); if (i !== -1) l.splice(i, 1); },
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
        return {
            nonce: cfg.nonce,
            sandbox: sg,
            attachPort(p2) {
                vmPort = p2;
                for (const fn of (wl.get('message') || []).slice()) {
                    fn({ data: { type: 'tt-th:port', nonce: cfg.nonce }, ports: [vmPort] });
                }
            },
        };
    }

    try {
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
                                const targetVm = mountedVms.find((v) => v.nonce === data.nonce);
                                targetVm?.attachPort(transfer[0]);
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
                const sent = [];
                const p2 = { onmessage: null, start() {}, close() {}, postMessage() {} };
                const p1 = {
                    onmessage: null, start() {}, close() {}, sent,
                    postMessage(m) {
                        sent.push(structuredClone(m));
                        queueMicrotask(() => p2.onmessage?.({ data: structuredClone(m) }));
                    },
                };
                this.port1 = p1;
                this.port2 = p2;
                sentLogs.push(sent);
                vmPorts.push(p1);
            }
        });

        const bridge = /** @type {any} */ ({
            async listScopeScripts(scope) {
                return scope === 'global'
                    ? [makeScript({ id: 'g-floor', scopeKind: 'global', ownerId: '', contentSha256: 'sha-gf', approvedSha256: 'sha-gf' })]
                    : [];
            },
            emitEvent() {},
        });

        const mountedIframes = [];
        const runtime = createScopedScriptRuntime({
            container: /** @type {any} */ ({ append() {}, prepend() {} }),
            bridge,
            mountSandbox(opts) {
                const h = mountTavernHelperSandbox(opts);
                mountedIframes.push(h.iframe);
                const booted = bootVmFromSrcdoc(h.iframe.srcdoc);
                mountedVms.push(booted);
                for (const fn of (winListeners.get('message') || []).slice()) {
                    fn({ source: h.iframe.contentWindow, data: { type: 'tt-th:ready', nonce: booted.nonce } });
                }
                return /** @type {any} */ (h);
            },
        });

        // 1. Mount at messageId: 0, swipeId: 0, epoch: 1
        await runtime.syncContext(
            { stableChatId: 'chat-1', characterId: 'Alice', messageId: 0, swipeId: 0, lastMessageId: 1, latestSwipeId: 0 },
            { revision: 1, chatKey: 'chat-1', messageId: 0, swipeId: 0, lastMessageId: 1, latestSwipeId: 0, variables: { chat: { step: 1 } } },
            { epoch: 1 },
        );
        await flush();

        // 2. Switch messageId 0 -> 1 while repeating epoch: 1
        await runtime.syncContext(
            { stableChatId: 'chat-1', characterId: 'Alice', messageId: 1, swipeId: 0, lastMessageId: 1, latestSwipeId: 0 },
            null,
            { epoch: 1 },
        );
        await flush();

        const beforeRefreshMirrors = sentLogs[0].filter((m) => m.type === 'mirror_sync').length;
        const okMsgRefresh = runtime.refreshMirror({
            revision: 2, chatKey: 'chat-1', messageId: 1, swipeId: 0, lastMessageId: 1, latestSwipeId: 0,
            variables: { chat: { step: 2 } },
        });
        await flush();

        assert.equal(okMsgRefresh, true);
        const msgMirrors = sentLogs[0].filter((m) => m.type === 'mirror_sync');
        assert.ok(msgMirrors.length > beforeRefreshMirrors, 'refreshMirror after same-epoch messageId switch must NOT be dropped by Controller');
        assert.equal(msgMirrors.at(-1)?.contextEpoch, 2);
        assert.deepEqual(structuredClone(mountedVms[0].sandbox.getVariables({ type: 'chat' })), { step: 2 });
        assert.equal(mountedVms[0].sandbox.getCurrentMessageId(), 1);

        // 3. Switch swipeId 0 -> 1 while repeating epoch: 2
        await runtime.syncContext(
            { stableChatId: 'chat-1', characterId: 'Alice', messageId: 1, swipeId: 1, lastMessageId: 1, latestSwipeId: 1 },
            null,
            { epoch: 2 },
        );
        await flush();

        const beforeSwipeRefresh = sentLogs[0].filter((m) => m.type === 'mirror_sync').length;
        const okSwipeRefresh = runtime.refreshMirror({
            revision: 3, chatKey: 'chat-1', messageId: 1, swipeId: 1, lastMessageId: 1, latestSwipeId: 1,
            variables: { chat: { step: 3 } },
        });
        await flush();

        assert.equal(okSwipeRefresh, true);
        const swipeMirrors = sentLogs[0].filter((m) => m.type === 'mirror_sync');
        assert.ok(swipeMirrors.length > beforeSwipeRefresh, 'refreshMirror after same-epoch swipeId switch must NOT be dropped by Controller');
        assert.equal(swipeMirrors.at(-1)?.contextEpoch, 3);
        assert.deepEqual(structuredClone(mountedVms[0].sandbox.getVariables({ type: 'chat' })), { step: 3 });

        runtime.dispose();
    } finally {
        globalThis.document = prevDoc;
        globalThis.window = prevWin;
        globalThis.MessageChannel = prevMC;
    }
});

test('P1-R6-01B: same-chat preset switch P->Q without new mirror never replays P latestMirror under epoch 2 or leaks P preset vars', async () => {
    const { mountTavernHelperSandbox } = await import('../src/tauri/main/services/tavern-helper/sandbox-host-controller.js');
    const prevDoc = globalThis.document;
    const prevWin = globalThis.window;
    const prevMC = globalThis.MessageChannel;
    const winListeners = new Map();
    const mountedVms = new Map();
    const sentByScript = new Map();
    const flush = () => new Promise((r) => setTimeout(r, 10));

    function bootVmFromSrcdoc(scriptKey, srcdoc) {
        const cfgMatch = /const CFG = (\{[\s\S]*?\});\n/.exec(srcdoc);
        assert.ok(cfgMatch);
        const cfg = JSON.parse(cfgMatch[1]);
        const wl = new Map();
        const sg = {
            console, setTimeout, clearTimeout, queueMicrotask, Promise, URL, TextEncoder, TextDecoder,
            Math, Date, JSON, Map, Set, WeakMap, Proxy, Reflect, Object, Array, Error, TypeError, RangeError,
            RegExp, Number, String, Boolean, Symbol, parseInt, parseFloat, isNaN, isFinite,
            encodeURIComponent, decodeURIComponent,
            parent: { postMessage() {} },
            addEventListener(t, f) { const l = wl.get(t) || []; l.push(f); wl.set(t, l); },
            removeEventListener(t, f) { const l = wl.get(t) || []; const i = l.indexOf(f); if (i !== -1) l.splice(i, 1); },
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
        const entry = {
            scriptKey,
            nonce: cfg.nonce,
            initialMirror: cfg.initialMirror,
            sandbox: sg,
            attachPort(p2) {
                for (const fn of (wl.get('message') || []).slice()) {
                    fn({ data: { type: 'tt-th:port', nonce: cfg.nonce }, ports: [p2] });
                }
            },
        };
        mountedVms.set(scriptKey, entry);
        return entry;
    }

    try {
        let activeScriptKey = '';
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
                                for (const entry of mountedVms.values()) {
                                    if (entry.nonce === data.nonce) entry.attachPort(transfer[0]);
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
                const sent = [];
                const p2 = { onmessage: null, start() {}, close() {}, postMessage() {} };
                const p1 = {
                    onmessage: null, start() {}, close() {}, sent,
                    postMessage(m) {
                        sent.push(structuredClone(m));
                        queueMicrotask(() => p2.onmessage?.({ data: structuredClone(m) }));
                    },
                };
                this.port1 = p1;
                this.port2 = p2;
                sentByScript.set(activeScriptKey, sent);
            }
        });

        const store = {
            'global:': [makeScript({ id: 'g-persist', scopeKind: 'global', ownerId: '', contentSha256: 'sha-gp', approvedSha256: 'sha-gp' })],
            'preset:P': [makeScript({ id: 'p-script', scopeKind: 'preset', ownerId: 'P', contentSha256: 'sha-p', approvedSha256: 'sha-p' })],
            'preset:Q': [makeScript({ id: 'q-script', scopeKind: 'preset', ownerId: 'Q', contentSha256: 'sha-q', approvedSha256: 'sha-q' })],
        };
        const bridge = /** @type {any} */ ({
            async listScopeScripts(scope, ownerId) { return (store[`${scope}:${ownerId}`] || []).map((s) => ({ ...s })); },
            emitEvent() {},
        });

        const runtime = createScopedScriptRuntime({
            container: /** @type {any} */ ({ append() {}, prepend() {} }),
            bridge,
            mountSandbox(opts) {
                const key = makeScriptKey(opts.context.scriptScopeKind, opts.context.scriptOwnerId, opts.context.scriptId);
                activeScriptKey = key;
                const h = mountTavernHelperSandbox(opts);
                const entry = bootVmFromSrcdoc(key, h.iframe.srcdoc);
                for (const fn of (winListeners.get('message') || []).slice()) {
                    fn({ source: h.iframe.contentWindow, data: { type: 'tt-th:ready', nonce: entry.nonce } });
                }
                return /** @type {any} */ (h);
            },
        });

        const kGlobal = makeScriptKey('global', '', 'g-persist');
        const kPresetQ = makeScriptKey('preset', 'Q', 'q-script');

        // 1. Hydrate Chat 1 + Preset P with preset variable `{ owner: 'P' }`
        await runtime.syncContext(
            { stableChatId: 'chat-1', characterId: 'Alice', presetName: 'P' },
            { revision: 1, chatKey: 'chat-1', presetName: 'P', lastMessageId: 4, variables: { chat: { room: 'chat-1' }, preset: { owner: 'P' } } },
            { epoch: 1 },
        );
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'preset' })), { owner: 'P' });
        assert.equal(mountedVms.get(kGlobal).sandbox.getLastMessageId(), 4);

        // 2. Switch preset P -> Q on SAME chat with repeated epoch 1 and NO new mirror!
        const globalSentBefore = sentByScript.get(kGlobal).length;
        await runtime.syncContext(
            { stableChatId: 'chat-1', characterId: 'Alice', presetName: 'Q' },
            null,
            { epoch: 1 },
        );
        await flush();

        // No mirror_sync pushed after switch may carry preset P variables or presetName 'P'
        const postSwitchMirrors = sentByScript.get(kGlobal).slice(globalSentBefore).filter((m) => m.type === 'mirror_sync');
        for (const msg of postSwitchMirrors) {
            assert.equal(msg.mirror?.variables?.preset, undefined, 'old preset P variables must NEVER be replayed under epoch 2');
            assert.notEqual(msg.mirror?.presetName, 'P', 'old presetName P must NEVER be replayed under epoch 2');
        }

        // Surviving global VM MUST NOT see preset P's `{ owner: 'P' }`, while preserving same-chat vars & lastMessageId
        const globalSandbox = mountedVms.get(kGlobal).sandbox;
        assert.deepEqual(structuredClone(globalSandbox.getAllVariables().preset), {}, 'surviving global VM must not see old preset P variables');
        const presetRead = globalSandbox.getVariables({ type: 'preset' });
        assert.equal(typeof presetRead?.then, 'function', 'unhydrated preset Q must not synchronously return preset P variables');
        assert.deepEqual(structuredClone(globalSandbox.getVariables({ type: 'chat' })), { room: 'chat-1' });
        assert.equal(globalSandbox.getLastMessageId(), 4, 'same-chat preset switch must preserve lastMessageId');

        // Newly mounted Preset Q script VM MUST NOT receive preset P's variables either!
        const qEntry = mountedVms.get(kPresetQ);
        assert.ok(qEntry, 'Preset Q script must mount');
        assert.equal(qEntry.initialMirror?.variables?.preset, undefined, 'Preset Q initialMirror must not contain preset P variables');
        assert.deepEqual(structuredClone(qEntry.sandbox.getAllVariables().preset), {});

        runtime.dispose();
    } finally {
        globalThis.document = prevDoc;
        globalThis.window = prevWin;
        globalThis.MessageChannel = prevMC;
    }
});

test('R8-01(a) (P1-R7-01): same-chat character switch Alice->Bob without new mirror preserves lastMessageId and chat vars without reset or OOB error', async () => {
    const { mountTavernHelperSandbox } = await import('../src/tauri/main/services/tavern-helper/sandbox-host-controller.js');
    const prevDoc = globalThis.document;
    const prevWin = globalThis.window;
    const prevMC = globalThis.MessageChannel;
    const winListeners = new Map();
    const mountedVms = new Map();
    const sentByScript = new Map();
    const disposedScripts = [];
    const flush = () => new Promise((r) => setTimeout(r, 10));

    function bootVmFromSrcdoc(scriptKey, srcdoc) {
        const cfgMatch = /const CFG = (\{[\s\S]*?\});\n/.exec(srcdoc);
        assert.ok(cfgMatch);
        const cfg = JSON.parse(cfgMatch[1]);
        const wl = new Map();
        const sg = {
            console, setTimeout, clearTimeout, queueMicrotask, Promise, URL, TextEncoder, TextDecoder,
            Math, Date, JSON, Map, Set, WeakMap, Proxy, Reflect, Object, Array, Error, TypeError, RangeError,
            RegExp, Number, String, Boolean, Symbol, parseInt, parseFloat, isNaN, isFinite,
            encodeURIComponent, decodeURIComponent,
            parent: { postMessage() {} },
            addEventListener(t, f) { const l = wl.get(t) || []; l.push(f); wl.set(t, l); },
            removeEventListener(t, f) { const l = wl.get(t) || []; const i = l.indexOf(f); if (i !== -1) l.splice(i, 1); },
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
        const entry = {
            scriptKey,
            nonce: cfg.nonce,
            initialMirror: cfg.initialMirror,
            sandbox: sg,
            attachPort(p2) {
                for (const fn of (wl.get('message') || []).slice()) {
                    fn({ data: { type: 'tt-th:port', nonce: cfg.nonce }, ports: [p2] });
                }
            },
        };
        mountedVms.set(scriptKey, entry);
        return entry;
    }

    try {
        let activeScriptKey = '';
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
                                for (const entry of mountedVms.values()) {
                                    if (entry.nonce === data.nonce) entry.attachPort(transfer[0]);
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
                const sent = [];
                const p2 = { onmessage: null, start() {}, close() {}, postMessage() {} };
                const p1 = {
                    onmessage: null, start() {}, close() {}, sent,
                    postMessage(m) {
                        sent.push(structuredClone(m));
                        queueMicrotask(() => p2.onmessage?.({ data: structuredClone(m) }));
                    },
                };
                this.port1 = p1;
                this.port2 = p2;
                sentByScript.set(activeScriptKey, sent);
            }
        });

        const store = {
            'global:': [makeScript({ id: 'g-live', scopeKind: 'global', ownerId: '', contentSha256: 'sha-gl', approvedSha256: 'sha-gl' })],
            'character:Alice': [makeScript({ id: 'c-alice', scopeKind: 'character', ownerId: 'Alice', contentSha256: 'sha-ca', approvedSha256: 'sha-ca' })],
            'character:Bob': [makeScript({ id: 'c-bob', scopeKind: 'character', ownerId: 'Bob', contentSha256: 'sha-cb', approvedSha256: 'sha-cb' })],
        };
        const bridge = /** @type {any} */ ({
            async listScopeScripts(scope, ownerId) { return (store[`${scope}:${ownerId}`] || []).map((s) => ({ ...s })); },
            emitEvent() {},
        });

        const runtime = createScopedScriptRuntime({
            container: /** @type {any} */ ({ append() {}, prepend() {} }),
            bridge,
            mountSandbox(opts) {
                const key = makeScriptKey(opts.context.scriptScopeKind, opts.context.scriptOwnerId, opts.context.scriptId);
                activeScriptKey = key;
                const h = mountTavernHelperSandbox(opts);
                const origDispose = h.dispose;
                h.dispose = () => { disposedScripts.push(key); origDispose(); };
                const entry = bootVmFromSrcdoc(key, h.iframe.srcdoc);
                for (const fn of (winListeners.get('message') || []).slice()) {
                    fn({ source: h.iframe.contentWindow, data: { type: 'tt-th:ready', nonce: entry.nonce } });
                }
                return /** @type {any} */ (h);
            },
        });

        const kGlobal = makeScriptKey('global', '', 'g-live');
        const kAlice = makeScriptKey('character', 'Alice', 'c-alice');
        const kBob = makeScriptKey('character', 'Bob', 'c-bob');

        // 1. Mount Group Chat B with speaker Alice, 2 messages (lastMessageId: 1), live chat vars { k: 1 }, Alice char vars { hp: 100 }
        await runtime.syncContext(
            { stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' }, characterId: 'Alice', characterName: 'Alice' },
            {
                revision: 1,
                contextEpoch: 1,
                chatKey: 'B',
                characterId: 'Alice',
                chat: [{ mes: 'm0' }, { mes: 'm1' }],
                lastMessageId: 1,
                latestSwipeId: 0,
                variables: { chat: { k: 1 }, character: { hp: 100 } },
            },
            { epoch: 1, resetOnSwitch: true },
        );
        await flush();

        const globalSb = mountedVms.get(kGlobal).sandbox;
        assert.equal(globalSb.getLastMessageId(), 1);
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { k: 1 });
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'character' })), { hp: 100 });

        // 2. Switch speaker Alice -> Bob on SAME group chat B with NO new mirror!
        const sentBefore = sentByScript.get(kGlobal).length;
        await runtime.syncContext(
            { stableChatId: 'B', chatRef: { kind: 'group', chatId: 'B' }, characterId: 'Bob', characterName: 'Bob' },
            null,
            { epoch: 2, resetOnSwitch: true },
        );
        await flush();

        const postMsgs = sentByScript.get(kGlobal).slice(sentBefore);
        assert.equal(postMsgs.some((m) => m.reset === true), false, 'same-chat character switch must NEVER send reset:true');
        assert.ok(disposedScripts.includes(kAlice), 'Alice character script must be disposed');
        assert.ok(mountedVms.has(kBob), 'Bob character script must mount');
        assert.equal(mountedVms.get(kBob).initialMirror?.variables?.character, undefined, 'Bob must NOT inherit Alice character variables');

        // Surviving global VM preserves lastMessageId === 1, messages, and live chat vars { k: 1 } with ZERO OOB error!
        assert.equal(globalSb.getLastMessageId(), 1, 'same-chat character switch must preserve lastMessageId === 1');
        assert.equal(globalSb.SillyTavern.getContext().chat.length, 2, 'same-chat character switch must preserve chat messages');
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { k: 1 }, 'same-chat character switch must preserve live chat vars');
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat', message_id: 1 })), { k: 1 }, 'live floor 1 read must NOT throw OOB RangeError');
        assert.deepEqual(structuredClone(globalSb.getAllVariables().character), {}, 'Alice character variables must be cleared on switch to Bob');
        assert.equal(typeof globalSb.getVariables({ type: 'character' })?.then, 'function', 'unhydrated Bob must not synchronously return Alice character vars');

        runtime.dispose();
    } finally {
        globalThis.document = prevDoc;
        globalThis.window = prevWin;
        globalThis.MessageChannel = prevMC;
    }
});

test('R8-04 (P1-R7-02): syncContext switching to preset Q rejects old epoch-1 preset-P mirror and NEVER re-stamps it with epoch 2', async () => {
    const { mountTavernHelperSandbox } = await import('../src/tauri/main/services/tavern-helper/sandbox-host-controller.js');
    const prevDoc = globalThis.document;
    const prevWin = globalThis.window;
    const prevMC = globalThis.MessageChannel;
    const winListeners = new Map();
    const mountedVms = new Map();
    const sentByScript = new Map();
    const flush = () => new Promise((r) => setTimeout(r, 10));

    function bootVmFromSrcdoc(scriptKey, srcdoc) {
        const cfgMatch = /const CFG = (\{[\s\S]*?\});\n/.exec(srcdoc);
        assert.ok(cfgMatch);
        const cfg = JSON.parse(cfgMatch[1]);
        const wl = new Map();
        const sg = {
            console, setTimeout, clearTimeout, queueMicrotask, Promise, URL, TextEncoder, TextDecoder,
            Math, Date, JSON, Map, Set, WeakMap, Proxy, Reflect, Object, Array, Error, TypeError, RangeError,
            RegExp, Number, String, Boolean, Symbol, parseInt, parseFloat, isNaN, isFinite,
            encodeURIComponent, decodeURIComponent,
            parent: { postMessage() {} },
            addEventListener(t, f) { const l = wl.get(t) || []; l.push(f); wl.set(t, l); },
            removeEventListener(t, f) { const l = wl.get(t) || []; const i = l.indexOf(f); if (i !== -1) l.splice(i, 1); },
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
        const entry = {
            scriptKey,
            nonce: cfg.nonce,
            initialMirror: cfg.initialMirror,
            sandbox: sg,
            attachPort(p2) {
                for (const fn of (wl.get('message') || []).slice()) {
                    fn({ data: { type: 'tt-th:port', nonce: cfg.nonce }, ports: [p2] });
                }
            },
        };
        mountedVms.set(scriptKey, entry);
        return entry;
    }

    try {
        let activeScriptKey = '';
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
                                for (const entry of mountedVms.values()) {
                                    if (entry.nonce === data.nonce) entry.attachPort(transfer[0]);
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
                const sent = [];
                const p2 = { onmessage: null, start() {}, close() {}, postMessage() {} };
                const p1 = {
                    onmessage: null, start() {}, close() {}, sent,
                    postMessage(m) {
                        sent.push(structuredClone(m));
                        queueMicrotask(() => p2.onmessage?.({ data: structuredClone(m) }));
                    },
                };
                this.port1 = p1;
                this.port2 = p2;
                sentByScript.set(activeScriptKey, sent);
            }
        });

        const store = {
            'global:': [makeScript({ id: 'g-r8', scopeKind: 'global', ownerId: '', contentSha256: 'sha-gr8', approvedSha256: 'sha-gr8' })],
            'preset:P': [makeScript({ id: 'p-old', scopeKind: 'preset', ownerId: 'P', contentSha256: 'sha-po', approvedSha256: 'sha-po' })],
            'preset:Q': [makeScript({ id: 'q-new', scopeKind: 'preset', ownerId: 'Q', contentSha256: 'sha-qn', approvedSha256: 'sha-qn' })],
        };
        const bridge = /** @type {any} */ ({
            async listScopeScripts(scope, ownerId) { return (store[`${scope}:${ownerId}`] || []).map((s) => ({ ...s })); },
            emitEvent() {},
        });

        const runtime = createScopedScriptRuntime({
            container: /** @type {any} */ ({ append() {}, prepend() {} }),
            bridge,
            mountSandbox(opts) {
                const key = makeScriptKey(opts.context.scriptScopeKind, opts.context.scriptOwnerId, opts.context.scriptId);
                activeScriptKey = key;
                const h = mountTavernHelperSandbox(opts);
                const entry = bootVmFromSrcdoc(key, h.iframe.srcdoc);
                for (const fn of (winListeners.get('message') || []).slice()) {
                    fn({ source: h.iframe.contentWindow, data: { type: 'tt-th:ready', nonce: entry.nonce } });
                }
                return /** @type {any} */ (h);
            },
        });

        const kGlobal = makeScriptKey('global', '', 'g-r8');
        const kPresetQ = makeScriptKey('preset', 'Q', 'q-new');

        // 1. Hydrate Chat B + Preset P at epoch 1
        const oldPresetPMirror = {
            revision: 1,
            contextEpoch: 1,
            chatKey: 'B',
            presetName: 'P',
            lastMessageId: 2,
            variables: { chat: { k: 1 }, preset: { owner: 'P' } },
        };
        await runtime.syncContext(
            { stableChatId: 'B', characterId: 'Alice', presetName: 'P' },
            oldPresetPMirror,
            { epoch: 1 },
        );
        await flush();
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'preset' })), { owner: 'P' });

        // 2. Switch to Preset Q at epoch 2 while caller passes old epoch-1 preset-P mirror!
        const sentBefore = sentByScript.get(kGlobal).length;
        await runtime.syncContext(
            { stableChatId: 'B', characterId: 'Alice', presetName: 'Q' },
            oldPresetPMirror,
            { epoch: 2 },
        );
        await flush();

        // Also try a stale epoch-1 mirror omitting presetName (only stale contextEpoch: 1) via options.mirror
        await runtime.syncContext(
            { stableChatId: 'B', characterId: 'Alice', presetName: 'Q' },
            null,
            { epoch: 2, mirror: { revision: 2, contextEpoch: 1, chatKey: 'B', variables: { preset: { owner: 'stale-epoch-1' } } } },
        );
        await flush();

        const postMirrors = sentByScript.get(kGlobal).slice(sentBefore).filter((m) => m.type === 'mirror_sync');
        for (const msg of postMirrors) {
            assert.equal(msg.mirror?.variables?.preset, undefined, 'stale epoch-1 preset-P mirror must NEVER be re-stamped with epoch 2 and forwarded');
            assert.notEqual(msg.mirror?.presetName, 'P', 'stale presetName P must NEVER be forwarded after switch to Q');
        }

        const globalSb = mountedVms.get(kGlobal).sandbox;
        assert.deepEqual(structuredClone(globalSb.getAllVariables().preset), {}, 'stale preset P variables must NOT leak into preset Q');
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { k: 1 }, 'same-chat vars must remain intact');
        assert.equal(globalSb.getLastMessageId(), 2, 'same-chat lastMessageId must remain intact');

        const qEntry = mountedVms.get(kPresetQ);
        assert.ok(qEntry, 'Preset Q script must mount');
        assert.equal(qEntry.initialMirror?.variables?.preset, undefined, 'Preset Q initialMirror must NOT contain stale preset P variables');

        // 3. Also verify applyMirrorPatch / refreshMirror rejects conflicting aliases without bumping lastAppliedEpoch
        assert.equal(runtime.refreshMirror({ chatKey: 'B', stableChatId: 'A', chatId: 'A', contextEpoch: 99, variables: { chat: { poisoned: 1 } } }), false);
        assert.equal(runtime.refreshMirror({ chatKey: 'B', presetName: 'P', contextEpoch: 99, variables: { preset: { leaked: 1 } } }), false);
        assert.equal(runtime.refreshMirror({ chatKey: 'B', revision: 3, variables: { chat: { k: 2 } } }, 2), true, 'lastAppliedEpoch must stay 2 (NOT bumped to 99)');
        await flush();
        assert.deepEqual(structuredClone(globalSb.getVariables({ type: 'chat' })), { k: 2 });

        runtime.dispose();
    } finally {
        globalThis.document = prevDoc;
        globalThis.window = prevWin;
        globalThis.MessageChannel = prevMC;
    }
});

/** Helper creating a live DOM + Prelude VM harness for R9 ScopedScriptRuntime integration tests. */
async function withLiveScopedRuntimeHarness(store, fn, extraBridge = {}) {
    const { mountTavernHelperSandbox } = await import('../src/tauri/main/services/tavern-helper/sandbox-host-controller.js');
    const prevDoc = globalThis.document;
    const prevWin = globalThis.window;
    const prevMC = globalThis.MessageChannel;
    const winListeners = new Map();
    const mountedVms = new Map();
    const sentByScript = new Map();
    const disposedScripts = [];
    const savedChats = [];
    const flush = () => new Promise((r) => setTimeout(r, 12));

    function bootVmFromSrcdoc(scriptKey, srcdoc) {
        const cfgMatch = /const CFG = (\{[\s\S]*?\});\n/.exec(srcdoc);
        assert.ok(cfgMatch);
        const cfg = JSON.parse(cfgMatch[1]);
        const wl = new Map();
        const sg = {
            console, setTimeout, clearTimeout, queueMicrotask, Promise, URL, TextEncoder, TextDecoder,
            Math, Date, JSON, Map, Set, WeakMap, Proxy, Reflect, Object, Array, Error, TypeError, RangeError,
            RegExp, Number, String, Boolean, Symbol, parseInt, parseFloat, isNaN, isFinite,
            encodeURIComponent, decodeURIComponent,
            parent: { postMessage() {} },
            addEventListener(t, f) { const l = wl.get(t) || []; l.push(f); wl.set(t, l); },
            removeEventListener(t, f) { const l = wl.get(t) || []; const i = l.indexOf(f); if (i !== -1) l.splice(i, 1); },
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
        const entry = {
            scriptKey,
            nonce: cfg.nonce,
            initialMirror: cfg.initialMirror,
            initialContext: cfg.initialContext,
            sandbox: sg,
            attachPort(p2) {
                for (const fn of (wl.get('message') || []).slice()) {
                    fn({ data: { type: 'tt-th:port', nonce: cfg.nonce }, ports: [p2] });
                }
            },
        };
        mountedVms.set(scriptKey, entry);
        return entry;
    }

    try {
        let activeScriptKey = '';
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
                                for (const entry of mountedVms.values()) {
                                    if (entry.nonce === data.nonce) entry.attachPort(transfer[0]);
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
                const sent = [];
                const p2 = { onmessage: null, start() {}, close() {}, postMessage(m) { queueMicrotask(() => p1.onmessage?.({ data: structuredClone(m) })); } };
                const p1 = {
                    onmessage: null, start() {}, close() {}, sent,
                    postMessage(m) {
                        sent.push(structuredClone(m));
                        queueMicrotask(() => p2.onmessage?.({ data: structuredClone(m) }));
                    },
                };
                this.port1 = p1;
                this.port2 = p2;
                sentByScript.set(activeScriptKey, sent);
            }
        });

        const bridge = /** @type {any} */ ({
            async listScopeScripts(scope, ownerId) { return (store[`${scope}:${ownerId}`] || []).map((s) => ({ ...s })); },
            emitEvent() {},
            ...extraBridge,
        });

        const runtime = createScopedScriptRuntime({
            container: /** @type {any} */ ({ append() {}, prepend() {} }),
            bridge,
            mountSandbox(opts) {
                const key = makeScriptKey(opts.context.scriptScopeKind, opts.context.scriptOwnerId, opts.context.scriptId);
                activeScriptKey = key;
                const h = mountTavernHelperSandbox({
                    ...opts,
                    onSaveChat: async (ctx) => { savedChats.push(ctx.stableChatId); },
                });
                const origDispose = h.dispose;
                h.dispose = () => { disposedScripts.push(key); origDispose(); };
                const entry = bootVmFromSrcdoc(key, h.iframe.srcdoc);
                for (const fn of (winListeners.get('message') || []).slice()) {
                    fn({ source: h.iframe.contentWindow, data: { type: 'tt-th:ready', nonce: entry.nonce } });
                }
                return /** @type {any} */ (h);
            },
        });

        try {
            await fn({ runtime, bridge, mountedVms, sentByScript, disposedScripts, savedChats, flush });
        } finally {
            runtime.dispose();
        }
    } finally {
        globalThis.document = prevDoc;
        globalThis.window = prevWin;
        globalThis.MessageChannel = prevMC;
    }
}

test('R9-01 (P1-R8-01): same-chat switch when getContextSnapshot fails/returns null MUST NOT reset chat (Native Shell host & runtime)', async () => {
    // 1. Native Shell host contract: mounts ScopedScriptRuntime via canonical mirror builder and NEVER synthesizes createEmptyResetMirror
    const nativeHostSrc = await fs.readFile(
        path.resolve(process.cwd(), 'src/scripts/tauri/ui/native-shell/runtime/nativeRuntimeHost.ts'),
        'utf8',
    );
    assert.ok(nativeHostSrc.includes('createScopedScriptRuntime'), 'nativeRuntimeHost.ts must create ScopedScriptRuntime');
    assert.ok(nativeHostSrc.includes('buildCanonicalSandboxMirror'), 'nativeRuntimeHost.ts must build canonical sandbox mirrors');
    assert.equal(nativeHostSrc.includes('createEmptyResetMirror'), false, 'nativeRuntimeHost.ts must NOT synthesize createEmptyResetMirror');

    // 2. Live end-to-end verification via formal syncScopedRuntimeWithSnapshot helper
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
    const { mountTavernHelperSandbox } = await import('../src/tauri/main/services/tavern-helper/sandbox-host-controller.js');
    const prevDoc = globalThis.document, prevWin = globalThis.window, prevMC = globalThis.MessageChannel;
    const winListeners = new Map(), sentMsgs = [];
    try {
        globalThis.window = /** @type {any} */ ({
            addEventListener(t, f) { const l = winListeners.get(t) || []; l.push(f); winListeners.set(t, l); },
            removeEventListener(t, f) { const l = winListeners.get(t) || []; const i = l.indexOf(f); if (i !== -1) l.splice(i, 1); },
        });
        globalThis.document = /** @type {any} */ ({
            createElement: () => ({ style: {}, srcdoc: '', contentWindow: { postMessage() {} }, setAttribute() {}, removeAttribute() {}, remove() {} }),
        });
        globalThis.MessageChannel = /** @type {any} */ (class {
            constructor() { this.port1 = { onmessage: null, start() {}, close() {}, postMessage(m) { sentMsgs.push(structuredClone(m)); } }; this.port2 = {}; }
        });
        const handle = mountTavernHelperSandbox({
            container: /** @type {any} */ ({ append() {}, prepend() {} }), html: '<div></div>', headless: true, bridge: null,
            context: { stableChatId: 'B', characterId: 'Bob' }, contextEpoch: 2,
            initialMirror: { revision: 10, chatKey: 'B', variables: { chat: { v: 10 } } },
        });
        const nonceMatch = /"nonce":"([^"]+)"/.exec(handle.iframe.srcdoc);
        assert.ok(nonceMatch);
        for (const f of (winListeners.get('message') || []).slice()) f({ source: handle.iframe.contentWindow, data: { type: 'tt-th:ready', nonce: nonceMatch[1] } });
        handle.syncMirror({ chatKey: 'B', revision: 4, reset: true, variables: { chat: { v: 4 } } }, { reset: true, contextEpoch: 2 });
        handle.syncMirror({ chatKey: 'B', revision: 6, variables: { chat: { v: 6 } } }, { contextEpoch: 2 });
        assert.equal(sentMsgs.filter((m) => m.type === 'mirror_sync').length, 0, 'Controller handle.syncMirror MUST reject same-chat reset rev 4 AND subsequent rev 6');
        handle.syncMirror({ chatKey: 'B', revision: 11, variables: { chat: { v: 11 } } }, { contextEpoch: 2 });
        assert.equal(sentMsgs.filter((m) => m.type === 'mirror_sync').length, 1, 'Controller handle.syncMirror MUST accept rev 11 > 10');
        handle.dispose();
    } finally {
        globalThis.document = prevDoc; globalThis.window = prevWin; globalThis.MessageChannel = prevMC;
    }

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

test('R11-08 (P2-R10-01 + P2-R10-02): deep epoch stripping clears nested snapshot/mirror epochs on reuse, and Alice->Bob switch clears AliceBook immediately with granular charVars/charBooks hydration', async () => {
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

test('R12-03 (Item C): ST string numeric characterId "0" projects cleanly through context adapter while non-index "0" vs "Alice" still collides', async () => {
    // 1. Native Shell host contract: syncs context & mirror via ScopedScriptRuntime and buildCanonicalSandboxMirror
    const nativeHostSrc = await fs.readFile(
        path.resolve(process.cwd(), 'src/scripts/tauri/ui/native-shell/runtime/nativeRuntimeHost.ts'),
        'utf8',
    );
    assert.ok(nativeHostSrc.includes('syncContext('), 'nativeRuntimeHost.ts must sync context into ScopedScriptRuntime');
    assert.ok(nativeHostSrc.includes('refreshMirror('), 'nativeRuntimeHost.ts must refresh mirrors into ScopedScriptRuntime');
    assert.ok(nativeHostSrc.includes('buildCanonicalSandboxMirror'), 'nativeRuntimeHost.ts must construct canonical sandbox mirrors');

    // 2. Production-shape SillyTavern context where setCharacterId() stores stringified array index "0"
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

test('R12-08 (Item I): stampMirrorEpoch strips deeply nested epochs (depth >= 5) cleanly and terminates on cyclic graphs', () => {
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
    // Input object was not mutated
    assert.equal(deep.snapshot.mirror.identity.context.snapshot.epoch, 2);

    // Cycle safety: self-referencing container graph terminates cleanly without infinite recursion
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
