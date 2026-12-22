import test from 'node:test';
import assert from 'node:assert/strict';

import { TAVERN_SCRIPT_SANDBOX_ATTR, TAVERN_TRUSTED_SANDBOX_ATTR, buildScopeContext } from '../src/tauri/main/services/tavern-helper/protocol.js';
import { mountTavernHelperSandbox } from '../src/tauri/main/services/tavern-helper/sandbox-host-controller.js';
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
import {
    createSandboxVm,
    makeScript,
    withLiveScopedRuntimeHarness,
    withMockDomHost,
} from './helpers/tavern-helper-vm-harness.mjs';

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

    const mountAttempts = [];
    const mountSandbox = (opts) => {
        mountAttempts.push(opts.context.scriptScopeKind);
        assert.equal(opts.sandboxAttr, TAVERN_TRUSTED_SANDBOX_ATTR);
        assert.equal(opts.headless, true);
        assert.equal(opts.trustTier, 'trusted');
        assert.ok(/allow-same-origin/i.test(opts.sandboxAttr));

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
    assert.deepEqual(mountAttempts.sort(), ['global', 'preset']);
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
        const { sandbox: sandboxGlobal, hostPort: p1 } = createSandboxVm({
            initialContext: opts.initialContext || {},
            initialMirror: opts.initialMirror || null,
            scopeContext: buildScopeContext(opts.context || {}),
            iframeName: opts.iframeName || 'tt-script-vm',
            contextEpoch: typeof opts.contextEpoch === 'number' ? opts.contextEpoch : 0,
        });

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
    await withMockDomHost(async ({ container, completeHandshake }) => {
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
            container,
            bridge,
            mountSandbox(opts) {
                const h = mountTavernHelperSandbox(opts);
                mountedIframe = h.iframe;
                return /** @type {any} */ (h);
            },
        });

        await runtime.syncContext({ characterId: 'Alice', characterName: 'Alice', stableChatId: 'chat-1' }, null, { epoch: 1 });
        const port = completeHandshake(mountedIframe);

        // Queue blocking RPC #1 and follow-up RPC #2, then immediately revoke script approval!
        port.onmessage({ data: { type: 'rpc', id: 1, method: 'replaceVariables', params: { variables: { n: 1 }, option: { scope: 'global' } }, orderedWrite: true, contextEpoch: 1 } });
        port.onmessage({ data: { type: 'rpc', id: 2, method: 'replaceVariables', params: { variables: { n: 2 }, option: { scope: 'global' } }, orderedWrite: true, contextEpoch: 1 } });
        await new Promise((r) => setTimeout(r, 10));

        await runtime.revokeScriptApproval({ scope: 'character', ownerId: 'Alice', id: 'c-abort' });
        releaseBlockingWrite();
        await new Promise((r) => setTimeout(r, 20));

        assert.deepEqual(executedWrites, [{ n: 1 }], 'revoking script approval must immediately abort queued RPC #2');
        runtime.dispose();
    });

    // Same-chat syncContext identity refresh preserves synchronous getLastMessageId() in Prelude
    const { sandbox: sg, hostPort: p1 } = createSandboxVm({
        scopeContext: buildScopeContext({ stableChatId: 'chat-keep', presetName: 'P1', lastMessageId: 4 }),
        initialMirror: { revision: 1, chatKey: 'chat-keep', lastMessageId: 4, variables: { chat: { ok: true } } },
        contextEpoch: 1,
    });
    assert.equal(sg.TavernHelper.getLastMessageId(), 4);
    p1.postMessage({ type: 'context_identity_sync', replace: true, contextEpoch: 1, scopeContext: buildScopeContext({ stableChatId: 'chat-keep', presetName: 'P2' }) });
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(sg.TavernHelper.getLastMessageId(), 4, 'same-chat identity refresh without lastMessageId must preserve sync lastMessageId');
});

test('P1-R5-01: syncContext chat switch without epoch or with repeated epoch advances epoch and rejects queued writes from previous chat', async () => {
    await withMockDomHost(async ({ container, completeHandshake }) => {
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
            container,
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
        const port = completeHandshake(mountedIframe);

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
    });
});

test('P1-R6-01A: same-epoch messageId and swipeId switches keep Runtime and Controller epochs aligned so refreshMirror succeeds', async () => {
    const store = {
        'global:': [makeScript({ id: 'g-floor', scopeKind: 'global', ownerId: '', contentSha256: 'sha-gf', approvedSha256: 'sha-gf' })],
    };
    await withLiveScopedRuntimeHarness(store, async ({ runtime, mountedVms, sentByScript, flush }) => {
        const kGlobal = makeScriptKey('global', '', 'g-floor');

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

        const beforeRefreshMirrors = sentByScript.get(kGlobal).filter((m) => m.type === 'mirror_sync').length;
        const okMsgRefresh = runtime.refreshMirror({
            revision: 2, chatKey: 'chat-1', messageId: 1, swipeId: 0, lastMessageId: 1, latestSwipeId: 0,
            variables: { chat: { step: 2 } },
        });
        await flush();

        assert.equal(okMsgRefresh, true);
        const msgMirrors = sentByScript.get(kGlobal).filter((m) => m.type === 'mirror_sync');
        assert.ok(msgMirrors.length > beforeRefreshMirrors, 'refreshMirror after same-epoch messageId switch must NOT be dropped by Controller');
        assert.equal(msgMirrors.at(-1)?.contextEpoch, 2);
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { step: 2 });
        assert.equal(mountedVms.get(kGlobal).sandbox.getCurrentMessageId(), 1);

        // 3. Switch swipeId 0 -> 1 while repeating epoch: 2
        await runtime.syncContext(
            { stableChatId: 'chat-1', characterId: 'Alice', messageId: 1, swipeId: 1, lastMessageId: 1, latestSwipeId: 1 },
            null,
            { epoch: 2 },
        );
        await flush();

        const beforeSwipeRefresh = sentByScript.get(kGlobal).filter((m) => m.type === 'mirror_sync').length;
        const okSwipeRefresh = runtime.refreshMirror({
            revision: 3, chatKey: 'chat-1', messageId: 1, swipeId: 1, lastMessageId: 1, latestSwipeId: 1,
            variables: { chat: { step: 3 } },
        });
        await flush();

        assert.equal(okSwipeRefresh, true);
        const swipeMirrors = sentByScript.get(kGlobal).filter((m) => m.type === 'mirror_sync');
        assert.ok(swipeMirrors.length > beforeSwipeRefresh, 'refreshMirror after same-epoch swipeId switch must NOT be dropped by Controller');
        assert.equal(swipeMirrors.at(-1)?.contextEpoch, 3);
        assert.deepEqual(structuredClone(mountedVms.get(kGlobal).sandbox.getVariables({ type: 'chat' })), { step: 3 });
    });
});

test('P1-R6-01B: same-chat preset switch P->Q without new mirror never replays P latestMirror under epoch 2 or leaks P preset vars', async () => {
    const store = {
        'global:': [makeScript({ id: 'g-persist', scopeKind: 'global', ownerId: '', contentSha256: 'sha-gp', approvedSha256: 'sha-gp' })],
        'preset:P': [makeScript({ id: 'p-script', scopeKind: 'preset', ownerId: 'P', contentSha256: 'sha-p', approvedSha256: 'sha-p' })],
        'preset:Q': [makeScript({ id: 'q-script', scopeKind: 'preset', ownerId: 'Q', contentSha256: 'sha-q', approvedSha256: 'sha-q' })],
    };
    await withLiveScopedRuntimeHarness(store, async ({ runtime, mountedVms, sentByScript, flush }) => {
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
    });
});

test('R8-01(a) (P1-R7-01): same-chat character switch Alice->Bob without new mirror preserves lastMessageId and chat vars without reset or OOB error', async () => {
    const store = {
        'global:': [makeScript({ id: 'g-live', scopeKind: 'global', ownerId: '', contentSha256: 'sha-gl', approvedSha256: 'sha-gl' })],
        'character:Alice': [makeScript({ id: 'c-alice', scopeKind: 'character', ownerId: 'Alice', contentSha256: 'sha-ca', approvedSha256: 'sha-ca' })],
        'character:Bob': [makeScript({ id: 'c-bob', scopeKind: 'character', ownerId: 'Bob', contentSha256: 'sha-cb', approvedSha256: 'sha-cb' })],
    };
    await withLiveScopedRuntimeHarness(store, async ({ runtime, mountedVms, sentByScript, disposedScripts, flush }) => {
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
    });
});

test('R8-04 (P1-R7-02): syncContext switching to preset Q rejects old epoch-1 preset-P mirror and NEVER re-stamps it with epoch 2', async () => {
    const store = {
        'global:': [makeScript({ id: 'g-r8', scopeKind: 'global', ownerId: '', contentSha256: 'sha-gr8', approvedSha256: 'sha-gr8' })],
        'preset:P': [makeScript({ id: 'p-old', scopeKind: 'preset', ownerId: 'P', contentSha256: 'sha-po', approvedSha256: 'sha-po' })],
        'preset:Q': [makeScript({ id: 'q-new', scopeKind: 'preset', ownerId: 'Q', contentSha256: 'sha-qn', approvedSha256: 'sha-qn' })],
    };
    await withLiveScopedRuntimeHarness(store, async ({ runtime, mountedVms, sentByScript, flush }) => {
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
    });
});

test('Phase B R1 (P1-02): ScopedScriptRuntime evicts failed sandboxes on handshake timeout or failed lifecycleState and remounts fresh healthy handle', async () => {
    // Part 1: Real mountTavernHelperSandbox times out on mount #1 -> evicted & disposed -> reconcileScope remounts fresh healthy handle #2
    await withMockDomHost(async ({ container, completeHandshake }) => {
        const script = makeScript({
            id: 'g-self-heal',
            scopeKind: 'global',
            ownerId: '',
            contentSha256: 'sha-heal',
            approvedSha256: 'sha-heal',
            buttons: [{ name: 'Ping', visible: true }],
        });
        const bridge = /** @type {any} */ ({
            async listScopeScripts(scope) { return scope === 'global' ? [script] : []; },
            emitEvent() {},
        });

        /** @type {Array<ReturnType<typeof mountTavernHelperSandbox>>} */
        const handles = [];
        /** @type {Array<{ code: string; operation: string }>} */
        const violations = [];
        let stateChanges = 0;

        const runtime = createScopedScriptRuntime({
            container,
            bridge,
            subscribeScopeChanges: false,
            onStateChange: () => { stateChanges += 1; },
            onViolation: (v) => { violations.push({ code: v.code, operation: v.operation }); },
            mountSandbox(opts) {
                const h = mountTavernHelperSandbox({
                    ...opts,
                    handshakeTimeoutMs: 25,
                    reportError: () => {},
                });
                handles.push(h);
                // Complete handshake starting on mount #2 (mount #1 deliberately stalls and times out)
                if (handles.length >= 2) {
                    completeHandshake(h.iframe);
                }
                return /** @type {any} */ (h);
            },
        });

        try {
            await runtime.syncContext({ stableChatId: 'chat-heal' });
            assert.equal(handles.length, 1);
            assert.equal(handles[0].getLifecycleState(), 'mounting');

            const stateBeforeTimeout = stateChanges;
            await new Promise((r) => setTimeout(r, 60));

            // Timed-out handle #1 MUST be evicted & disposed automatically via onMountFailed
            assert.equal(handles[0].getLifecycleState(), 'disposed', 'evicted failed handle must be disposed');
            assert.ok(stateChanges > stateBeforeTimeout, 'eviction must notify state listeners');
            assert.ok(
                violations.some((v) => v.code === 'TAVERN_HELPER_SANDBOX_MOUNT_FAILED' && v.operation === 'handshakeTimeout'),
                'handshake timeout must surface TAVERN_HELPER_SANDBOX_MOUNT_FAILED violation',
            );
            assert.equal(runtime.triggerButton({ scope: 'global', ownerId: '', id: 'g-self-heal' }, 'Ping'), false, 'evicted dead handle must not receive button events');

            // Subsequent reconcileScope MUST mount a brand-new healthy handle #2 instead of reusing dead handle #1
            await runtime.reconcileScope('global', '');
            assert.equal(handles.length, 2, 'reconcileScope must mount a fresh replacement sandbox');
            assert.equal(handles[1].getLifecycleState(), 'ready');
            assert.equal(runtime.triggerButton({ scope: 'global', ownerId: '', id: 'g-self-heal' }, 'Ping'), true, 'fresh healthy handle must accept button events');
        } finally {
            runtime.dispose();
        }
    });

    // Part 2: Dead handle reporting getLifecycleState() === 'failed' (even without onMountFailed callback) is replaced on next syncContext
    {
        const script = makeScript({
            id: 'g-stale-failed',
            scopeKind: 'global',
            ownerId: '',
            contentSha256: 'sha-sf',
            approvedSha256: 'sha-sf',
            buttons: [{ name: 'Run', visible: true }],
        });
        /** @type {Array<{ state: 'mounting' | 'ready' | 'failed' | 'disposed'; disposed: boolean; events: string[] }>} */
        const mockHandles = [];

        const runtime = createScopedScriptRuntime({
            container: /** @type {any} */ ({}),
            bridge: /** @type {any} */ ({
                async listScopeScripts(scope) { return scope === 'global' ? [script] : []; },
                emitEvent() {},
            }),
            subscribeScopeChanges: false,
            mountSandbox() {
                const rec = { state: /** @type {'mounting' | 'ready' | 'failed' | 'disposed'} */ ('ready'), disposed: false, events: /** @type {string[]} */ ([]) };
                mockHandles.push(rec);
                return /** @type {any} */ ({
                    iframe: {},
                    getLifecycleState: () => rec.state,
                    updateContext: () => 0,
                    updateThemeVars: () => {},
                    syncMirror: () => {},
                    emitEvent: (evt) => { rec.events.push(evt); },
                    dispose: () => {
                        rec.disposed = true;
                        rec.state = 'disposed';
                    },
                });
            },
        });

        try {
            await runtime.syncContext({ stableChatId: 'chat-sf-1' });
            assert.equal(mockHandles.length, 1);

            // Simulate silent transition to 'failed' without triggering onMountFailed
            mockHandles[0].state = 'failed';
            assert.equal(runtime.triggerButton({ scope: 'global', ownerId: '', id: 'g-stale-failed' }, 'Run'), false);

            // Next syncContext MUST dispose dead handle #1 and mount fresh handle #2
            await runtime.syncContext({ stableChatId: 'chat-sf-1' });
            assert.equal(mockHandles.length, 2);
            assert.equal(mockHandles[0].disposed, true, 'dead failed handle must be disposed on replacement');
            assert.equal(mockHandles[1].state, 'ready');
            assert.equal(runtime.triggerButton({ scope: 'global', ownerId: '', id: 'g-stale-failed' }, 'Run'), true);
            assert.deepEqual(mockHandles[1].events, ['script_button:g-stale-failed:Run']);
        } finally {
            runtime.dispose();
        }
    }

    // Part 3: Synchronous mount failure (real Tauri register_sandbox_document sync throw) is never cached and remounts cleanly after recovery
    await withMockDomHost(async ({ container, winListeners }) => {
        let shouldThrowSync = true;
        let registeredHtml = '';
        globalThis.window.isTauri = true;
        globalThis.window.__TAURI_INTERNALS__ = {
            invoke: (command, args) => {
                if (command === 'register_sandbox_document') {
                    if (shouldThrowSync) throw new Error('sync mount failure');
                    registeredHtml = args.html;
                    return Promise.resolve('tok-recovered');
                }
                if (command === 'revoke_sandbox_document') return Promise.resolve(null);
                throw new Error(`Unexpected command: ${command}`);
            },
            convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
        };

        const script = makeScript({
            id: 'g-sync-fail',
            scopeKind: 'global',
            ownerId: '',
            contentSha256: 'sha-sync-fail',
            approvedSha256: 'sha-sync-fail',
            buttons: [{ name: 'Act', visible: true }],
        });
        /** @type {Array<ReturnType<typeof mountTavernHelperSandbox>>} */
        const handles = [];
        const runtime = createScopedScriptRuntime({
            container,
            bridge: /** @type {any} */ ({
                async listScopeScripts(scope) { return scope === 'global' ? [script] : []; },
                emitEvent() {},
            }),
            subscribeScopeChanges: false,
            mountSandbox(opts) {
                const h = mountTavernHelperSandbox({
                    ...opts, trustTier: 'isolated', sandboxAttr: TAVERN_SCRIPT_SANDBOX_ATTR, reportError: () => {},
                });
                handles.push(h);
                return /** @type {any} */ (h);
            },
        });

        try {
            await runtime.syncContext({ stableChatId: 'chat-sync-fail' });
            assert.equal(handles.length, 1);
            assert.equal(handles[0].getLifecycleState(), 'disposed', 'synchronously failed handle must be immediately disposed and never cached');
            assert.equal(runtime.triggerButton({ scope: 'global', ownerId: '', id: 'g-sync-fail' }, 'Act'), false);

            // Recover IPC -> reconcileScope mounts a healthy replacement
            shouldThrowSync = false;
            await runtime.reconcileScope('global', '');
            await new Promise((r) => setTimeout(r, 15));
            assert.equal(handles.length, 2);
            const nonceMatch = /"nonce":"([^"]+)"/.exec(registeredHtml);
            assert.ok(nonceMatch);
            for (const fn of (winListeners.get('message') || []).slice()) {
                fn({ source: handles[1].iframe.contentWindow, data: { type: 'tt-th:ready', nonce: nonceMatch[1] } });
            }
            assert.equal(handles[1].getLifecycleState(), 'ready');
            assert.equal(runtime.triggerButton({ scope: 'global', ownerId: '', id: 'g-sync-fail' }, 'Act'), true);
        } finally {
            runtime.dispose();
        }
    });

    // 3. triggerButton() immediately evicts & disposes a silently-failed handle (without onMountFailed callback) so reconcileScope remounts fresh
    {
        let mountCount = 0;
        let firstHandleState = 'ready';
        let firstDisposeCalls = 0;
        let secondSendCalls = 0;
        let stateChangeCount = 0;
        const script = makeScript({
            scopeKind: 'global',
            ownerId: '',
            id: 'g-silent-fail',
            name: 'SilentFailScript',
            content: 'console.log("silent-fail");',
            contentSha256: 'sha-silent-fail',
            approvedSha256: 'sha-silent-fail',
            buttons: [{ name: 'Trigger', visible: true }],
        });

        const runtime = createScopedScriptRuntime({
            container: /** @type {any} */ ({ append() {} }),
            bridge: /** @type {any} */ ({
                async listScopeScripts(scope) { return scope === 'global' ? [script] : []; },
            }),
            subscribeScopeChanges: false,
            onStateChange() { stateChangeCount += 1; },
            mountSandbox() {
                mountCount += 1;
                if (mountCount === 1) {
                    return /** @type {any} */ ({
                        iframe: {},
                        getLifecycleState: () => firstHandleState,
                        updateContext: () => 0,
                        syncMirror() {},
                        emitEvent() {},
                        sendEvent() {},
                        dispose() { firstDisposeCalls += 1; },
                    });
                }
                return /** @type {any} */ ({
                    iframe: {},
                    getLifecycleState: () => 'ready',
                    updateContext: () => 0,
                    syncMirror() {},
                    emitEvent() {},
                    sendEvent() { secondSendCalls += 1; },
                    dispose() {},
                });
            },
        });

        try {
            await runtime.syncContext({ stableChatId: 'chat-silent-fail' });
            assert.equal(mountCount, 1);

            // Handle transitions to 'failed' silently without invoking onMountFailed
            firstHandleState = 'failed';
            const stateBeforeEvict = stateChangeCount;
            assert.equal(runtime.triggerButton({ scope: 'global', ownerId: '', id: 'g-silent-fail' }, 'Trigger'), false);
            assert.equal(firstDisposeCalls, 1, 'triggerButton() must immediately dispose and evict silently-failed handle');
            assert.equal(stateChangeCount, stateBeforeEvict + 1, 'triggerButton() eviction must notify state listeners');

            // Subsequent triggerButton() sees the evicted entry is gone (does NOT re-dispose)
            assert.equal(runtime.triggerButton({ scope: 'global', ownerId: '', id: 'g-silent-fail' }, 'Trigger'), false);
            assert.equal(firstDisposeCalls, 1);

            // Reconcile mounts a fresh replacement handle
            await runtime.reconcileScope('global', '');
            assert.equal(mountCount, 2);
            assert.equal(runtime.triggerButton({ scope: 'global', ownerId: '', id: 'g-silent-fail' }, 'Trigger'), true);
            assert.equal(secondSendCalls, 1);
        } finally {
            runtime.dispose();
        }
    }
});
