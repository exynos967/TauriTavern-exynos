import test from 'node:test';
import assert from 'node:assert/strict';
import { access, readFile } from 'node:fs/promises';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { REQUIRED_RUNTIME_PATHS } from '../scripts/stage-frontend-dist.mjs';
import { FloorRuntimeAdmission } from '../src/scripts/tauri/ui/native-shell/runtime/floorAdmission.ts';
import { createPreviewShellClient } from '../src/scripts/tauri/ui/native-shell/ipc/previewFixture.ts';
import { createNativeShellClient, createBridgeAdapter } from '../src/scripts/tauri/ui/native-shell/ipc/client.ts';
import { extractStateIdFromExtra, mapCharacter, normalizePresetApiId } from '../src/scripts/tauri/ui/native-shell/ipc/mappers.ts';
import { createNativeShellStore, deriveScriptRuntimeSnapshot } from '../src/scripts/tauri/ui/native-shell/store/shellStore.ts';
import {
    createNativeShellCommandBus,
    registerNativeShellAssistantTools,
} from '../src/scripts/tauri/ui/native-shell/commands/shellCommandBus.ts';
import { createNativeRuntimeHost } from '../src/scripts/tauri/ui/native-shell/runtime/nativeRuntimeHost.ts';
import { buildCanonicalSandboxMirror } from '../src/scripts/tauri/ui/native-shell/runtime/sandboxMirror.ts';

const REPO_ROOT = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');

test('src/index.html is the clean Native React 19 Shell entry and retired legacy ST shell artifacts are removed', async () => {
    const html = await readFile(path.join(REPO_ROOT, 'src/index.html'), 'utf8');
    assert.match(html, /id="tt-native-root"/);
    assert.match(html, /native-shell\.bundle\.css/);
    assert.match(html, /native-shell\.bundle\.js/);
    assert.doesNotMatch(html, /jquery|app-importmap\.js|script\.js|init\.js|toastr|select2/i);

    for (const retiredPath of ['src/native.html', 'src/script.js', 'src/init.js', 'packages/app-use']) {
        await assert.rejects(
            access(path.join(REPO_ROOT, retiredPath)),
            (error) => error?.code === 'ENOENT',
            `Expected retired legacy path to be removed: ${retiredPath}`,
        );
    }
});

test('stage-frontend-dist declares Native Shell runtime paths without legacy importmap or init.js', () => {
    assert.ok(REQUIRED_RUNTIME_PATHS.includes('index.html'));
    assert.ok(REQUIRED_RUNTIME_PATHS.includes('dist/lib.react.bundle.js'));
    assert.ok(REQUIRED_RUNTIME_PATHS.includes('scripts/tauri/ui/native-shell/dist/native-shell.bundle.js'));
    assert.ok(REQUIRED_RUNTIME_PATHS.includes('scripts/tauri/ui/native-shell/dist/native-shell.bundle.css'));
    assert.equal(REQUIRED_RUNTIME_PATHS.includes('dist/app-importmap.js'), false);
    assert.equal(REQUIRED_RUNTIME_PATHS.includes('init.js'), false);
    assert.equal(REQUIRED_RUNTIME_PATHS.includes('native.html'), false);
});

test('FloorRuntimeAdmission enforces LRU eviction, unpin re-admission of displaced visible floors, and reset (P2-08)', () => {
    const admission = new FloorRuntimeAdmission(3);
    admission.setVisibleFloors(['f0', 'f1', 'f2']);
    admission.setVisibleFloors(['f1', 'f2', 'f3']);
    assert.equal(admission.isActive('f0'), false);
    assert.equal(admission.isActive('f3'), true);

    // Exact Codex repro: unpinning b must immediately re-admit displaced visible floor a.
    const single = new FloorRuntimeAdmission(1);
    single.setVisibleFloors(['a']);
    single.pinFloor('b');
    assert.deepEqual(single.getActiveFloors(), ['b']);
    single.unpinFloor('b');
    assert.deepEqual(single.getActiveFloors(), ['a'], 'visible floor a must be re-admitted on unpin');

    single.reset();
    assert.deepEqual(single.getActiveFloors(), []);
    assert.deepEqual(single.getStats(), { activeCount: 0, maxActiveSlots: 1, pinnedCount: 0 });
});

test('P0-01: 1,000-message tail window preserves exact absolute messageId for edit, swipe+state sync, and delete', async () => {
    const client = createPreviewShellClient({ longChatMessages: 1000 });
    const store = createNativeShellStore(client);
    await store.bootstrap();

    const snap = store.getSnapshot();
    assert.equal(snap.totalMessages, 1000);
    assert.equal(snap.startIndex, 800);
    assert.equal(snap.hasMoreBefore, true);
    assert.equal(snap.indexAuthoritative, true);
    assert.equal(snap.messages.length, 200);
    assert.equal(snap.messages[0]?.messageId, 800);
    assert.equal(snap.messages[199]?.messageId, 999);

    // Edit floor #999 — must mutate absolute floor 999, NOT floor 199!
    await store.editMessage(999, 'Updated absolute floor 999');
    const fullAfterEdit = await client.loadChatMessages('lin-qinghe.png', '2026-12-20@clocktower-snow.jsonl', 1000);
    assert.equal(fullAfterEdit.messages[999]?.content, 'Updated absolute floor 999');
    assert.match(fullAfterEdit.messages[199]?.content ?? '', /^Floor #199/);

    // Switch swipe on floor #999 — must sync stateId & swipe-scoped chat variables!
    await store.switchSwipe(999, 1);
    assert.equal(store.getSnapshot().messages.find((m) => m.messageId === 999)?.stateId, 'st_long_999_1');
    assert.equal(store.getSnapshot().chatVariables['swipeSlot'], 1);

    // Delete floor #998 — must remove absolute floor 998, NOT floor 198!
    await store.deleteMessage(998);
    const fullAfterDelete = await client.loadChatMessages('lin-qinghe.png', '2026-12-20@clocktower-snow.jsonl', 1000);
    assert.equal(fullAfterDelete.totalMessages, 999);
    assert.match(fullAfterDelete.messages[198]?.content ?? '', /^Floor #198/);
});

test('P0-02: Fork Branch persists a real separate chat leaving original chat intact across reload', async () => {
    const client = createPreviewShellClient();
    const store = createNativeShellStore(client);
    await store.bootstrap();

    const sourceFile = store.getSnapshot().selectedChatFile;
    const sourceStableId = store.getSnapshot().stableChatId;
    assert.equal(store.getSnapshot().messages.length, 3);

    await store.forkBranchFromMessage(1);
    const forkedSnap = store.getSnapshot();
    assert.notEqual(forkedSnap.selectedChatFile, sourceFile);
    assert.notEqual(forkedSnap.stableChatId, sourceStableId);
    assert.equal(forkedSnap.messages.length, 2);

    // Original chat must still have all 3 original messages untouched on reload.
    const reloadedSource = await client.loadChatMessages('lin-qinghe.png', sourceFile ?? '');
    assert.equal(reloadedSource.messages.length, 3);
    assert.equal(reloadedSource.stableChatId, sourceStableId);
});

test('P0-03 & P1-10: Bridge deleteChatMessages is atomic on multi/duplicate/out-of-order IDs and replaceVariables drops omitted keys', async () => {
    const client = createPreviewShellClient();
    const store = createNativeShellStore(client);
    await store.bootstrap();

    const ctx = {
        chatRef: { kind: 'character', characterId: 'lin-qinghe', fileName: '2026-12-20@clocktower-snow.jsonl' },
        stableChatId: store.getSnapshot().stableChatId ?? '',
    };
    await client.createChatMessage(ctx, { role: 'user', name: '调查员', content: 'floor-3', sendDate: '2026-12-20 22:20' });
    const before = await client.loadChatMessages('lin-qinghe.png', '2026-12-20@clocktower-snow.jsonl');
    assert.equal(before.messages.length, 4);
    const keep2 = before.messages[2]?.content;
    const keep3 = before.messages[3]?.content;

    const bridge = createBridgeAdapter(client, { getState: store.getSnapshot });
    const delRes = await bridge.deleteChatMessages(ctx, [1, 0, 1]);
    assert.equal(delRes.deleted, 2);

    const after = await client.loadChatMessages('lin-qinghe.png', '2026-12-20@clocktower-snow.jsonl');
    assert.deepEqual(after.messages.map((m) => m.content), [keep2, keep3]);

    // P1-10: replaceVariables must replace (dropping omitted keys like trust/location) and return revision/scopeKey.
    const replaced = await bridge.replaceVariables(ctx, { hp: 80 }, { scope: 'chat' });
    assert.deepEqual(replaced.variables, { hp: 80 });
    assert.equal(typeof replaced.revision, 'number');
    assert.ok(replaced.revision > 0);
    assert.match(replaced.scopeKey ?? '', /^chat:/);
});

test('P1-02, P1-03, P1-04, P1-05, P1-06: race safety, mutex, cancel without empty reply, error rollback + retry, continue & regenerate', async () => {
    const baseClient = createPreviewShellClient();
    let releaseSlowChar;
    let shouldFailStream = false;
    const wrappedClient = {
        ...baseClient,
        loadChatMessages: async (avatar, fileName, maxLines) => {
            if (avatar === 'lyra-vance.png' && releaseSlowChar) {
                await new Promise((resolve) => { releaseSlowChar = resolve; });
            }
            return baseClient.loadChatMessages(avatar, fileName, maxLines);
        },
        streamChatCompletion: async (input, handlers) => {
            if (shouldFailStream) {
                shouldFailStream = false;
                throw new Error('Upstream 503');
            }
            return baseClient.streamChatCompletion(input, handlers);
        },
    };
    const store = createNativeShellStore(wrappedClient);
    await store.bootstrap();

    // P1-04: Continue + immediate stop must NOT append empty assistant reply or mutate variables.
    const countBeforeStop = store.getSnapshot().messages.length;
    const contentBeforeStop = store.getSnapshot().messages.at(-1)?.content;
    const affectionBeforeStop = store.getSnapshot().chatVariables['affection'];
    const genPromise = store.sendMessage('', { mode: 'continue' });
    // P1-03: Concurrent send while locked must reject immediately.
    await assert.rejects(store.sendMessage('concurrent'), /already in progress/i);
    await store.stopGeneration();
    await genPromise;
    assert.equal(store.getSnapshot().messages.length, countBeforeStop);
    assert.equal(store.getSnapshot().messages.at(-1)?.content, contentBeforeStop);
    assert.equal(store.getSnapshot().chatVariables['affection'], affectionBeforeStop);

    // P1-05: Provider error removes assistant placeholder, preserves user message, retry does not duplicate user message.
    shouldFailStream = true;
    await assert.rejects(store.sendMessage('测试失败重试'), /Upstream 503/);
    assert.equal(store.getSnapshot().canRetryLastMessage, true);
    assert.equal(store.getSnapshot().messages.at(-1)?.role, 'user');
    assert.equal(store.getSnapshot().messages.at(-1)?.content, '测试失败重试');
    const userCountAfterError = store.getSnapshot().messages.filter((m) => m.content === '测试失败重试').length;
    assert.equal(userCountAfterError, 1);

    await store.retryLastMessage();
    assert.equal(store.getSnapshot().messages.filter((m) => m.content === '测试失败重试').length, 1);
    assert.equal(store.getSnapshot().messages.at(-1)?.role, 'assistant');

    // P1-06: Regenerate adds a new swipe onto the existing assistant floor rather than adding a new floor.
    const floorCountBeforeRegen = store.getSnapshot().messages.length;
    const swipesBeforeRegen = store.getSnapshot().messages.at(-1)?.swipes.length ?? 0;
    await store.sendMessage('', { mode: 'regenerate' });
    assert.equal(store.getSnapshot().messages.length, floorCountBeforeRegen);
    assert.equal(store.getSnapshot().messages.at(-1)?.swipes.length, swipesBeforeRegen + 1);

    // P1-02: Rapid A -> B switch drops late A response.
    releaseSlowChar = () => {};
    const slowA = store.selectCharacter('lyra-vance.png');
    await store.selectCharacter('haruka-studio.png');
    releaseSlowChar();
    await slowA;
    assert.equal(store.getSnapshot().selectedCharacterAvatar, 'haruka-studio.png');
});

test('P1-08 & P1-09: 7 variable scopes are strictly isolated and script/extension require target identity', async () => {
    const client = createPreviewShellClient();
    const store = createNativeShellStore(client);
    await store.bootstrap();

    const chatVarsBefore = { ...store.getSnapshot().chatVariables };
    await store.setVariable('preset', 'presetValue', 42);
    assert.deepEqual(store.getSnapshot().chatVariables, chatVarsBefore, 'preset write must never overwrite chatVariables');

    await assert.rejects(store.setVariable('script', 'x', 1), /scriptTarget/i);
    await assert.rejects(store.setVariable('extension', 'x', 1), /extensionId/i);

    await store.setVariable('extension', 'themeFlag', 'amber', { extensionId: 'native-shell' });
    const loadedExt = await store.loadScopeVariables({ scope: 'extension', extensionId: 'native-shell' });
    assert.equal(loadedExt.variables['themeFlag'], 'amber');
    assert.deepEqual(store.getSnapshot().chatVariables, chatVarsBefore);
});

test('P0-04, P1-01, P1-11, P1-13, P1-14, P2-02..P2-07: Real Rust IPC wire contract fidelity', async () => {
    const calls = [];
    const mockInvoke = async (cmd, args = {}) => {
        calls.push({ cmd, args });
        if (cmd === 'start_compiled_chat_completion_stream') {
            return {
                streamId: args.streamId,
                effectiveStateId: 'st_compiled_1',
                nextVariables: { affection: 80 },
                provenance: { totalTokens: 120, pieces: [{ label: 'Preset', segment: 'static_prefix', sourceKind: 'preset', tokens: 120 }] },
            };
        }
        if (cmd === 'read_generation_stream') {
            return { status: 'done', events: [{ type: 'chunk', seq: 1, data: '{"choices":[{"delta":{"content":"Hi"}}]}' }, { type: 'done', seq: 2 }] };
        }
        if (cmd === 'close_generation_stream') return null;
        if (cmd === 'save_preset' || cmd === 'delete_preset') return { name: args.dto?.name ?? '' };
        if (cmd === 'world_info_engine_handle' && args.request?.action === 'get_entry') {
            throw new Error('SQLite disk I/O error');
        }
        if (cmd === 'update_tauritavern_settings') {
            return { perf_profile: 'auto', chat_virtualization_enabled: true, cold_swipes_enabled: true, codemirror_editor_enabled: true, generation_notifications_enabled: false, allow_keys_exposure: false };
        }
        if (cmd === 'sync_handle') throw new Error('LAN daemon unavailable');
        return {};
    };

    const tauriClient = createNativeShellClient({ invoke: mockInvoke });
    assert.equal(tauriClient.mode, 'tauri');

    // P0-04: streamChatCompletion calls start_compiled_chat_completion_stream with full CompileChatContextDto.
    const tokens = [];
    const genRes = await tauriClient.streamChatCompletion(
        {
            context: { chatRef: { kind: 'character', characterId: 'lin', fileName: 'c.jsonl' }, stableChatId: 'sc1', characterId: 'lin', characterName: 'Lin' },
            messages: [], userPrompt: 'hello', presetName: 'MyPreset', connectionRef: 'conn-1', worldBooks: ['BookA'], mode: 'continue',
        },
        { onToken: (d) => tokens.push(d) },
    );
    assert.equal(genRes.status, 'completed');
    assert.equal(genRes.text, 'Hi');
    assert.equal(genRes.stateId, 'st_compiled_1');
    const compileCall = calls.find((c) => c.cmd === 'start_compiled_chat_completion_stream');
    assert.equal(compileCall?.args.dto.presetName, 'MyPreset');
    assert.equal(compileCall?.args.dto.connectionRef, 'conn-1');
    assert.equal(compileCall?.args.dto.continueMode, true);
    assert.deepEqual(compileCall?.args.dto.extraWorldBooks, ['BookA']);

    // P1-13: textgen normalizes to textgenerationwebui.
    assert.equal(normalizePresetApiId('textgen'), 'textgenerationwebui');
    await tauriClient.savePreset('textgen', 'MyTextGen', '{}');
    assert.equal(calls.find((c) => c.cmd === 'save_preset')?.args.dto.apiId, 'textgenerationwebui');

    // P1-14: Non-NotFound read error must abort upsertWorldEntry instead of overwriting hidden fields!
    await assert.rejects(tauriClient.upsertWorldEntry('BookA', { uid: 1, comment: 'c', keys: ['k'], content: 'x' }), /SQLite disk I\/O error/);
    assert.equal(calls.some((c) => c.cmd === 'world_info_engine_handle' && c.args.request?.action === 'upsert_entry'), false);

    // P1-11: Unattached ScopedScriptRuntime rejects triggerScriptButton (ZERO /echo fallback!).
    await assert.rejects(
        tauriClient.triggerScriptButton({}, { scope: 'global', ownerId: '', id: 's1' }, 'Run'),
        /ScopedScriptRuntime is not attached/i,
    );
    assert.equal(calls.some((c) => c.cmd === 'tavern_helper_handle' && c.args.request?.action === 'trigger_slash'), false);

    // P2-06 & P2-07: Sync error surfaced honestly; updateSettings uses returned DTO without extra get_tauritavern_settings!
    const sync = await tauriClient.getSyncStatus();
    assert.match(sync.queryError ?? '', /LAN daemon unavailable/);
    const updatedSettings = await tauriClient.updateSettings({ perfProfile: 'auto', generationNotificationsEnabled: false });
    assert.equal(updatedSettings.perfProfile, 'auto');
    assert.equal(updatedSettings.generationNotificationsEnabled, false);
    assert.equal(calls.some((c) => c.cmd === 'get_tauritavern_settings'), false);

    // P1-01 & P2-02: State pointer & compact V2/V3 character DTO extraction.
    assert.equal(extractStateIdFromExtra({ tauritavern: { stateId: 'st_primary' } }), 'st_primary');
    assert.equal(extractStateIdFromExtra({ tauritavern: { agent: { persistStateId: 'st_old', persistStateStatus: 'not_committed' } } }), null);
    assert.equal(extractStateIdFromExtra({ tauritavern: { agent: { persistStateId: 'st_ok', persistStateStatus: 'committed' } } }), 'st_ok');
    const compactChar = mapCharacter({
        avatar: 'alice.png', name: 'Alice', description: '', first_mes: '', chat_size: 4096,
        json_data: JSON.stringify({ data: { description: 'V3 Desc', first_mes: 'V3 Hello', extensions: { world: 'Wonderland' } } }),
    });
    assert.equal(compactChar.description, 'V3 Desc');
    assert.equal(compactChar.firstMes, 'V3 Hello');
    assert.equal(compactChar.worldBook, 'Wonderland');
    assert.equal(compactChar.chatCount, null);
});

test('P1-12, P1-17, P2-11: CommandBus security, human-only script.approve, rollback on registration failure, and RuntimeHost lifecycle', async () => {
    const client = createPreviewShellClient();
    const store = createNativeShellStore(client);
    await store.bootstrap();
    const bus = createNativeShellCommandBus(store);

    // Unknown argument key & assistant self-approval rejected cleanly.
    const badExtraKey = await bus.execute('shell.navigate', { view: 'chat', injected: true });
    assert.equal(badExtraKey.ok, false);
    const assistantApprove = await bus.execute(
        'script.approve',
        { scope: 'preset', ownerId: 'TauriTavern RP Narrative v2', id: 'dice-fate-roller', expectedSha256: 'abc' },
        { caller: 'assistant' },
    );
    assert.equal(assistantApprove.ok, false);

    // Sensitive arguments redacted in audit log.
    await bus.execute('state.setVariable', { scope: 'chat', key: 'apiKey', value: 'super-secret-value-123' });
    const lastAudit = store.getSnapshot().commandAuditLog.at(-1);
    assert.notEqual(lastAudit?.args['value'], 'super-secret-value-123');

    // Assistant tool registration excludes script.approve, supports unregister via RuntimeHost, and rolls back on failure.
    const registered = new Map();
    const disabled = [];
    const fakeToolsApi = {
        register: async (def, handler) => { registered.set(`extension/${def.extensionId}:${def.name}`, { def, handler }); },
        setEnabled: async (id, enabled) => { if (!enabled) disabled.push(id); },
        list: async () => [],
    };
    const bridge = createBridgeAdapter(client, { getState: store.getSnapshot });
    const host = createNativeRuntimeHost({ store, client, bridge, commandBus: bus, container: null, toolsApi: fakeToolsApi });
    const status = await host.ready();
    assert.equal(status.assistantToolsRegistered, true);
    assert.equal(registered.has('extension/native-shell:script.approve'), false, 'script.approve must require human confirmation');
    assert.equal(registered.has('extension/native-shell:shell.navigate'), true);

    await host.dispose();
    assert.equal(disabled.length, status.registeredToolIds.length);

    // Partial registration failure rolls back already-registered tools.
    const rolledBack = [];
    let count = 0;
    const flakyApi = {
        register: async () => { count += 1; if (count === 3) throw new Error('boom'); },
        setEnabled: async (id, enabled) => { if (!enabled) rolledBack.push(id); },
        list: async () => [],
    };
    await assert.rejects(registerNativeShellAssistantTools(flakyApi, bus), /boom/);
    assert.equal(rolledBack.length, 2);

    // Derived snapshot cleanly excludes unapproved scripts.
    const derived = deriveScriptRuntimeSnapshot(store.getSnapshot().scripts);
    assert.equal(derived.pendingApprovals.length, 1);
});

test('R2-P0-01: streamChatCompletion drains 65, 128, and 129 buffered chunks across 64-event batches and sets discardPending accurately', async () => {
    const baseCtx = {
        chatRef: { kind: 'character', characterId: 'lin', fileName: 'c.jsonl' },
        stableChatId: 'sc_r2_p0_01',
        characterId: 'lin',
        characterName: 'Lin',
    };

    const runBatchedCase = async (chunkCount, mode = 'chat') => {
        const calls = [];
        const allEvents = [];
        let expectedText = '';
        for (let i = 1; i <= chunkCount; i += 1) {
            const token = `c${i}|`;
            expectedText += token;
            allEvents.push({
                type: 'chunk',
                seq: i,
                data: JSON.stringify({ choices: [{ delta: { content: token } }] }),
            });
        }
        allEvents.push({ type: 'done', seq: chunkCount + 1 });

        let readCalls = 0;
        const mockInvoke = async (cmd, args = {}) => {
            calls.push({ cmd, args });
            if (cmd === 'start_compiled_chat_completion_stream') {
                return {
                    streamId: args.streamId,
                    effectiveStateId: `st_batch_${chunkCount}`,
                    provenance: { totalTokens: chunkCount, pieces: [] },
                };
            }
            if (cmd === 'read_generation_stream') {
                readCalls += 1;
                assert.ok(readCalls <= 10, `Infinite read_generation_stream loop detected for ${chunkCount} chunks`);
                const afterSeq = typeof args.afterSeq === 'number' ? args.afterSeq : 0;
                const batch = allEvents.filter((evt) => evt.seq > afterSeq).slice(0, 64);
                return { status: 'done', events: batch };
            }
            if (cmd === 'close_generation_stream') return true;
            return {};
        };

        const tauriClient = createNativeShellClient({ invoke: mockInvoke });
        const received = [];
        const res = await tauriClient.streamChatCompletion(
            { context: baseCtx, messages: [], userPrompt: `chunks=${chunkCount}`, mode },
            { onToken: (delta) => received.push(delta) },
        );

        assert.equal(res.status, 'completed');
        assert.equal(received.length, chunkCount);
        assert.equal(res.text, expectedText);
        assert.equal(readCalls, Math.ceil((chunkCount + 1) / 64));

        const closeCall = calls.find((c) => c.cmd === 'close_generation_stream');
        assert.deepEqual(closeCall?.args, {
            streamId: res.generationId,
            discardPending: mode === 'impersonate',
        });
    };

    await runBatchedCase(65, 'chat');
    await runBatchedCase(128, 'chat');
    await runBatchedCase(129, 'chat');
    await runBatchedCase(65, 'impersonate');

    // Error stream closes with discardPending: true.
    {
        const calls = [];
        const errClient = createNativeShellClient({
            invoke: async (cmd, args = {}) => {
                calls.push({ cmd, args });
                if (cmd === 'start_compiled_chat_completion_stream') return { streamId: args.streamId, provenance: { totalTokens: 0, pieces: [] } };
                if (cmd === 'read_generation_stream') return { status: 'error', events: [{ type: 'error', seq: 1, message: 'Provider 502' }] };
                if (cmd === 'close_generation_stream') return true;
                return {};
            },
        });
        const errRes = await errClient.streamChatCompletion(
            { context: baseCtx, messages: [], userPrompt: 'err', mode: 'chat' },
            { onToken: () => {} },
        );
        assert.equal(errRes.status, 'error');
        assert.deepEqual(calls.find((c) => c.cmd === 'close_generation_stream')?.args, {
            streamId: errRes.generationId,
            discardPending: true,
        });
    }

    // Cancelled stream closes with discardPending: true.
    {
        const calls = [];
        const cancelClient = createNativeShellClient({
            invoke: async (cmd, args = {}) => {
                calls.push({ cmd, args });
                if (cmd === 'start_compiled_chat_completion_stream') return { streamId: args.streamId, provenance: { totalTokens: 0, pieces: [] } };
                if (cmd === 'read_generation_stream') return { status: 'cancelled', events: [] };
                if (cmd === 'close_generation_stream') return true;
                return {};
            },
        });
        const cancelRes = await cancelClient.streamChatCompletion(
            { context: baseCtx, messages: [], userPrompt: 'cancel', mode: 'chat' },
            { onToken: () => {} },
        );
        assert.equal(cancelRes.status, 'cancelled');
        assert.deepEqual(calls.find((c) => c.cmd === 'close_generation_stream')?.args, {
            streamId: cancelRes.generationId,
            discardPending: true,
        });
    }
});

test('R2-P0-02: concurrent double deleteMessage(0) rejects second call and leaves [M1, M2] intact', async () => {
    const client = createPreviewShellClient();
    const store = createNativeShellStore(client);
    await store.bootstrap();

    const initialContents = store.getSnapshot().messages.map((m) => m.content);
    assert.equal(initialContents.length, 3);
    const [, m1, m2] = initialContents;

    const results = await Promise.allSettled([store.deleteMessage(0), store.deleteMessage(0)]);
    const fulfilled = results.filter((r) => r.status === 'fulfilled');
    const rejected = results.filter((r) => r.status === 'rejected');
    assert.equal(fulfilled.length, 1);
    assert.equal(rejected.length, 1);
    const errMsg = rejected[0]?.reason instanceof Error ? rejected[0].reason.message : String(rejected[0]?.reason ?? '');
    assert.match(errMsg, /in progress|already|busy|mutat|stale|locked/i);

    assert.equal(store.getSnapshot().messages.length, 2);
    assert.deepEqual(store.getSnapshot().messages.map((m) => m.content), [m1, m2]);
    assert.equal(store.getSnapshot().isMutatingMessages, false);

    const reloaded = await client.loadChatMessages('lin-qinghe.png', '2026-12-20@clocktower-snow.jsonl');
    assert.deepEqual(reloaded.messages.map((m) => m.content), [m1, m2]);
});

test('R2-P0-03 & R2-P1-03: commitGenerationMessage DTO fidelity, discardPendingGenerationStream, and preview cancel/empty keep state untouched', async () => {
    const calls = [];
    const tauriClient = createNativeShellClient({
        invoke: async (cmd, args = {}) => {
            calls.push({ cmd, args });
            if (cmd === 'commit_native_generation_message') {
                return {
                    messageId: 2,
                    swipeId: 3,
                    stateId: 'st_compiled_42',
                    nextVariables: { affection: 76 },
                    nextGlobalVariables: { activeCampaign: '星渊钟楼' },
                    committedScopes: [],
                };
            }
            if (cmd === 'close_generation_stream') return true;
            return {};
        },
    });

    const committed = await tauriClient.commitGenerationMessage({
        characterAvatar: 'lin-qinghe.png',
        fileName: '2026-12-20@clocktower-snow.jsonl',
        mode: 'regenerate',
        targetMessageId: 2,
        streamId: 'ns_stream_42',
        name: '林清禾',
        content: 'Updated regenerated swipe reply',
        reasoning: 'Preserves extra and swipe_info',
        stateId: 'st_compiled_42',
        sendDate: '2026-12-20 22:30',
    });
    assert.deepEqual(calls.find((c) => c.cmd === 'commit_native_generation_message')?.args, {
        dto: {
            characterId: 'lin-qinghe',
            fileName: '2026-12-20@clocktower-snow.jsonl',
            mode: 'regenerate',
            targetMessageId: 2,
            streamId: 'ns_stream_42',
            name: '林清禾',
            content: 'Updated regenerated swipe reply',
            reasoning: 'Preserves extra and swipe_info',
            stateId: 'st_compiled_42',
            sendDate: '2026-12-20 22:30',
        },
    });
    assert.equal(committed.messageId, 2);
    assert.equal(committed.swipeId, 3);
    assert.equal(committed.stateId, 'st_compiled_42');
    assert.deepEqual(committed.nextVariables, { affection: 76 });
    assert.deepEqual(committed.nextGlobalVariables, { activeCampaign: '星渊钟楼' });

    await tauriClient.discardPendingGenerationStream('gen_x');
    assert.deepEqual(calls.find((c) => c.cmd === 'close_generation_stream')?.args, {
        streamId: 'gen_x',
        discardPending: true,
    });

    // Preview fixture: mid-stream cancel and empty text must NOT mutate chatVariables or branchStates.
    const preview = createPreviewShellClient();
    const initial = await preview.loadChatMessages('lin-qinghe.png', '2026-12-20@clocktower-snow.jsonl');
    const ctx = {
        chatRef: { kind: 'character', characterId: 'lin-qinghe', fileName: initial.fileName },
        stableChatId: initial.stableChatId,
        characterId: 'lin-qinghe',
        characterName: '林清禾',
    };
    const varsBefore = (await preview.getVariables(ctx, { scope: 'chat' })).variables;
    const statesBefore = await preview.listBranchStates('lin-qinghe.png', initial.fileName, initial.stableChatId);

    let midStreamGenId = '';
    const cancelledRes = await preview.streamChatCompletion(
        { context: ctx, messages: initial.messages, userPrompt: 'mid-stream cancel', mode: 'chat' },
        {
            onStart: (id) => { midStreamGenId = id; },
            onToken: () => { if (midStreamGenId) void preview.cancelGeneration(midStreamGenId); },
        },
    );
    assert.equal(cancelledRes.status, 'cancelled');
    assert.deepEqual((await preview.getVariables(ctx, { scope: 'chat' })).variables, varsBefore);
    assert.deepEqual(await preview.listBranchStates('lin-qinghe.png', initial.fileName, initial.stableChatId), statesBefore);

    // Empty text completion discarded via store leaves preview chatVariables and branchStates untouched.
    const discardedIds = [];
    let emptyGenId = '';
    const wrappedEmptyPreview = {
        ...preview,
        streamChatCompletion: async (input, handlers) => {
            const realRes = await preview.streamChatCompletion(input, { ...handlers, onToken: () => {} });
            emptyGenId = realRes.generationId;
            return { ...realRes, text: '' };
        },
        discardPendingGenerationStream: async (streamId) => {
            discardedIds.push(streamId);
            await preview.discardPendingGenerationStream(streamId);
        },
    };
    const store = createNativeShellStore(wrappedEmptyPreview);
    await store.bootstrap();
    await store.sendMessage('empty reply probe').catch(() => {});
    assert.ok(emptyGenId.length > 0);
    assert.ok(discardedIds.includes(emptyGenId));
    assert.deepEqual((await preview.getVariables(ctx, { scope: 'chat' })).variables, varsBefore);
    assert.deepEqual(await preview.listBranchStates('lin-qinghe.png', initial.fileName, initial.stableChatId), statesBefore);
    assert.deepEqual(store.getSnapshot().chatVariables, varsBefore);
});

test('R2-P1-01: bootstrap defaults selectedConnectionId to null and forwards explicit connectionRef + modelId to Rust DTOs', async () => {
    const preview = createPreviewShellClient();
    const store = createNativeShellStore(preview);
    await store.bootstrap();

    assert.equal(store.getSnapshot().selectedConnectionId, null);
    assert.equal(store.getSnapshot().selectedModelId, '');
    store.selectConnection('conn-claude');
    store.selectModelId('claude-sonnet-4-5');
    assert.equal(store.getSnapshot().selectedConnectionId, 'conn-claude');
    assert.equal(store.getSnapshot().selectedModelId, 'claude-sonnet-4-5');

    const calls = [];
    const tauriClient = createNativeShellClient({
        invoke: async (cmd, args = {}) => {
            calls.push({ cmd, args });
            if (cmd === 'start_compiled_chat_completion_stream') {
                return { streamId: args.streamId, provenance: { totalTokens: 10, pieces: [] } };
            }
            if (cmd === 'read_generation_stream') {
                return { status: 'done', events: [{ type: 'chunk', seq: 1, data: '{"choices":[{"delta":{"content":"ok"}}]}' }, { type: 'done', seq: 2 }] };
            }
            if (cmd === 'close_generation_stream') return true;
            if (cmd === 'compile_chat_context_preview') {
                return { totalTokens: 10, pieces: [], diagnostics: [], mutations: [] };
            }
            return {};
        },
    });

    await tauriClient.streamChatCompletion(
        {
            context: { chatRef: { kind: 'character', characterId: 'lin', fileName: 'c.jsonl' }, stableChatId: 'sc1', characterId: 'lin', characterName: 'Lin' },
            messages: [],
            userPrompt: 'hello',
            presetName: 'MyPreset',
            connectionRef: 'conn-claude',
            modelId: 'claude-sonnet-4-5',
            mode: 'chat',
        },
        { onToken: () => {} },
    );
    const streamCall = calls.find((c) => c.cmd === 'start_compiled_chat_completion_stream');
    assert.equal(streamCall?.args.dto.connectionRef, 'conn-claude');
    assert.equal(streamCall?.args.dto.modelId, 'claude-sonnet-4-5');

    await tauriClient.compileContextPreview({
        characterAvatar: 'lin-qinghe.png',
        characterName: '林清禾',
        fileName: 'c.jsonl',
        stableChatId: 'sc1',
        presetName: 'MyPreset',
        connectionRef: 'conn-deepseek',
        modelId: 'deepseek-reasoner',
        activeWorldBooks: ['BookA'],
    });
    const previewCall = calls.find((c) => c.cmd === 'compile_chat_context_preview');
    assert.equal(previewCall?.args.dto.connectionRef, 'conn-deepseek');
    assert.equal(previewCall?.args.dto.modelId, 'deepseek-reasoner');
});

test('R2-P1-02: cancelGeneration invokes close_generation_stream + cancel_generation; bridge.stopGenerationById invokes tavern_helper_handle', async () => {
    const calls = [];
    let closeReturn = true;
    let cancelReturn = false;
    const tauriClient = createNativeShellClient({
        invoke: async (cmd, args = {}) => {
            calls.push({ cmd, args });
            if (cmd === 'close_generation_stream') return closeReturn;
            if (cmd === 'cancel_generation') return cancelReturn;
            if (cmd === 'tavern_helper_handle' && args.request?.action === 'stop_generation_by_id') {
                return { stoppedIds: [args.request.generationId, 'child_stream_2'] };
            }
            return {};
        },
    });

    const cancelRes1 = await tauriClient.cancelGeneration('ns_1');
    assert.deepEqual(cancelRes1, { stopped: true });
    assert.deepEqual(calls.find((c) => c.cmd === 'close_generation_stream')?.args, {
        streamId: 'ns_1',
        discardPending: true,
    });
    assert.deepEqual(calls.find((c) => c.cmd === 'cancel_generation')?.args, { requestId: 'ns_1' });

    closeReturn = false;
    cancelReturn = true;
    assert.deepEqual(await tauriClient.cancelGeneration('ns_2'), { stopped: true });

    closeReturn = false;
    cancelReturn = false;
    assert.deepEqual(await tauriClient.cancelGeneration('ns_3'), { stopped: false });

    const bridge = createBridgeAdapter(tauriClient);
    const stopRes = await bridge.stopGenerationById('ns_1');
    assert.deepEqual(stopRes, { stoppedIds: ['ns_1', 'child_stream_2'] });
    assert.equal(
        calls.some((c) => c.cmd === 'tavern_helper_handle' && c.args.request?.action === 'stop_generation_by_id' && c.args.request?.generationId === 'ns_1'),
        true,
    );
});

test('R2-P1-04: post-commit hydrateChat failure sets needsChatReload=true and blocks Retry to prevent duplicate assistant reply', async () => {
    const baseClient = createPreviewShellClient();
    let assistantCommitted = false;
    let failPostCommitReload = true;
    const wrappedClient = {
        ...baseClient,
        commitGenerationMessage: async (input) => {
            const res = await baseClient.commitGenerationMessage(input);
            assistantCommitted = true;
            return res;
        },
        loadChatMessages: async (avatar, fileName, maxLines) => {
            if (assistantCommitted && failPostCommitReload) {
                throw new Error('SQLite busy on reload');
            }
            return baseClient.loadChatMessages(avatar, fileName, maxLines);
        },
    };

    const store = createNativeShellStore(wrappedClient);
    await store.bootstrap();

    await assert.rejects(store.sendMessage('hi'), /SQLite busy on reload/);
    assert.equal(assistantCommitted, true);
    assert.equal(store.getSnapshot().canRetryLastMessage, false);
    assert.equal(store.getSnapshot().needsChatReload, true);

    await assert.rejects(store.retryLastMessage());

    // Underlying persisted chat must have only 1 committed assistant reply (5 total floors, no duplicate).
    const persisted = await baseClient.loadChatMessages('lin-qinghe.png', '2026-12-20@clocktower-snow.jsonl');
    assert.equal(persisted.messages.length, 5);
    assert.equal(persisted.messages.at(-1)?.role, 'assistant');

    failPostCommitReload = false;
    await store.refreshActiveChat();
    assert.equal(store.getSnapshot().needsChatReload, false);
    assert.equal(store.getSnapshot().messages.length, 5);
});

test('R2-P1-06: bridge.generate and bridge.generateRaw invoke tavern_helper_handle and drain streamId via read_generation_stream', async () => {
    const calls = [];
    const streamEvents = [
        { type: 'chunk', seq: 1, data: '{"choices":[{"delta":{"content":"Hel"}}]}' },
        { type: 'chunk', seq: 2, data: '{"choices":[{"delta":{"content":"lo!"}}]}' },
        { type: 'done', seq: 3 },
    ];
    const tauriClient = createNativeShellClient({
        invoke: async (cmd, args = {}) => {
            calls.push({ cmd, args });
            if (cmd === 'tavern_helper_handle' && args.request?.action === 'generate') {
                return { generationId: 'th_gen_1', streaming: true, streamId: 'th_stream_1' };
            }
            if (cmd === 'tavern_helper_handle' && args.request?.action === 'generate_raw') {
                return { generationId: 'th_raw_1', streaming: false, text: 'raw response text' };
            }
            if (cmd === 'read_generation_stream') {
                const afterSeq = typeof args.afterSeq === 'number' ? args.afterSeq : 0;
                const batch = streamEvents.filter((e) => e.seq > afterSeq).slice(0, 2);
                return { status: 'done', events: batch };
            }
            if (cmd === 'close_generation_stream') return true;
            return {};
        },
    });

    const bridge = createBridgeAdapter(tauriClient);
    const ctx = {
        chatRef: { kind: 'character', characterId: 'lin-qinghe', fileName: '2026-12-20@clocktower-snow.jsonl' },
        stableChatId: 'chat_lin_clocktower_20261220',
    };
    const streamedChunks = [];
    const genRes = await bridge.generate(ctx, { user_input: 'hello', should_stream: true }, (chunk) => {
        streamedChunks.push(chunk);
    });
    assert.deepEqual(genRes, { generationId: 'th_gen_1', text: 'Hello!' });
    assert.deepEqual(streamedChunks, [
        { generationId: 'th_gen_1', token: 'Hel', fullText: 'Hel' },
        { generationId: 'th_gen_1', token: 'lo!', fullText: 'Hello!' },
    ]);
    assert.equal(
        calls.some((c) => c.cmd === 'tavern_helper_handle' && c.args.request?.action === 'generate' && c.args.request?.config?.user_input === 'hello'),
        true,
    );
    assert.equal(calls.filter((c) => c.cmd === 'read_generation_stream' && c.args.streamId === 'th_stream_1').length, 2);
    assert.deepEqual(calls.find((c) => c.cmd === 'close_generation_stream')?.args, {
        streamId: 'th_stream_1',
        discardPending: true,
    });

    const rawRes = await bridge.generateRaw(ctx, { prompt: 'raw prompt' });
    assert.deepEqual(rawRes, { generationId: 'th_raw_1', text: 'raw response text' });
    assert.equal(
        calls.some((c) => c.cmd === 'tavern_helper_handle' && c.args.request?.action === 'generate_raw' && c.args.request?.config?.prompt === 'raw prompt'),
        true,
    );
    assert.equal(calls.some((c) => c.cmd === 'start_compiled_chat_completion_stream'), false);
});

test('R2-P1-08: buildCanonicalSandboxMirror produces exact prelude-snapshot / prelude-mirror shape', async () => {
    const client = createPreviewShellClient();
    const store = createNativeShellStore(client);
    await store.bootstrap();

    const snap = store.getSnapshot();
    const mirror = buildCanonicalSandboxMirror(snap);

    assert.deepEqual(mirror.variables.chat, snap.chatVariables);
    assert.deepEqual(mirror.variables.global, snap.globalVariables);
    assert.equal(mirror.globalVariables, undefined, 'must emit pure projected mirror without raw snapshot aliases that flip isRawSnapshotDtoPayload');
    assert.equal(mirror.chatVariables, undefined);
    assert.equal(mirror.contextEpoch, 0);
    assert.equal(mirror.variables.chat['affection'], 74);
    assert.ok(Array.isArray(mirror.worldbooks.names));
    assert.ok(mirror.worldbooks.names.includes('星渊钟楼设定集'));
    assert.equal(mirror.worldbooks.charBooks.primary, '星渊钟楼设定集');
    assert.ok(Array.isArray(mirror.chat));
    assert.equal(mirror.chat.length, snap.messages.length);
    assert.equal(mirror.chat[2]?.message_id, 2);
    assert.equal(mirror.name1, '调查员');
    assert.equal(mirror.name2, '林清禾');
    assert.equal(mirror.chatId, snap.stableChatId);
});

test('R2-P1-09: continue/regenerate reject when tail floor is user; in-flight createNewChat and forkBranchFromMessage do not hijack after switch', async () => {
    const baseClient = createPreviewShellClient();
    let resolveCreate;
    let notifyCreateStarted;
    const createStarted = new Promise((resolve) => { notifyCreateStarted = resolve; });
    let resolveFork;
    let notifyForkStarted;
    const forkStarted = new Promise((resolve) => { notifyForkStarted = resolve; });

    const wrappedClient = {
        ...baseClient,
        createCharacterChat: async (input) => {
            notifyCreateStarted();
            await new Promise((resolve) => { resolveCreate = resolve; });
            return baseClient.createCharacterChat(input);
        },
        forkChatBranch: async (input) => {
            notifyForkStarted();
            await new Promise((resolve) => { resolveFork = resolve; });
            return baseClient.forkChatBranch(input);
        },
    };

    const store = createNativeShellStore(wrappedClient);
    await store.bootstrap();

    // Delete floor #2 so tail floor is user (floor #1) while an assistant floor (#0) still exists earlier.
    await store.deleteMessage(2);
    assert.equal(store.getSnapshot().messages.at(-1)?.role, 'user');
    assert.equal(store.getSnapshot().messages.some((m) => m.role === 'assistant'), true);
    await assert.rejects(store.sendMessage('', { mode: 'continue' }), /tail|last|assistant|user|cannot/i);
    await assert.rejects(store.sendMessage('', { mode: 'regenerate' }), /tail|last|assistant|user|cannot/i);

    // Switching character while createNewChat is in flight must stay on the newly selected character.
    const createPromise = store.createNewChat('late-created.jsonl');
    await createStarted;
    await store.selectCharacter('lyra-vance.png');
    resolveCreate();
    await createPromise;
    assert.equal(store.getSnapshot().selectedCharacterAvatar, 'lyra-vance.png');
    assert.equal(store.getSnapshot().selectedChatFile, '2026-12-19@dock-seven-case.jsonl');

    // Switching character while forkBranchFromMessage is in flight must stay on the newly selected character.
    const forkPromise = store.forkBranchFromMessage(0);
    await forkStarted;
    await store.selectCharacter('haruka-studio.png');
    resolveFork();
    await forkPromise;
    assert.equal(store.getSnapshot().selectedCharacterAvatar, 'haruka-studio.png');
    assert.equal(store.getSnapshot().selectedChatFile, '2026-12-20@ejs-workshop.jsonl');
});

test('R2-P2-02 & R2-P2-03: upsertWorldEntry null-vs-throw semantics, chat.sendMessage audit privacy, and AbortController triggers stopGeneration', async () => {
    // R2-P2-02: get_entry -> null creates new entry; ANY thrown error (even containing "not found") aborts without upsert_entry.
    const calls = [];
    let getEntryMode = 'null';
    const tauriClient = createNativeShellClient({
        invoke: async (cmd, args = {}) => {
            calls.push({ cmd, args });
            if (cmd === 'world_info_engine_handle' && args.request?.action === 'get_entry') {
                if (getEntryMode === 'null') return null;
                throw new Error('SQLite index table not found on disk');
            }
            if (cmd === 'world_info_engine_handle' && args.request?.action === 'upsert_entry') {
                return { bookName: args.request.bookName, uid: args.request.entry.uid, comment: args.request.entry.comment, keys: args.request.entry.key ?? [], content: args.request.entry.content };
            }
            return {};
        },
    });

    const created = await tauriClient.upsertWorldEntry('BookA', { uid: 77, comment: 'New Lore', keys: ['silver'], content: 'New body' });
    assert.equal(created.uid, 77);
    assert.equal(calls.some((c) => c.cmd === 'world_info_engine_handle' && c.args.request?.action === 'upsert_entry'), true);

    calls.length = 0;
    getEntryMode = 'throw_not_found';
    await assert.rejects(
        tauriClient.upsertWorldEntry('BookA', { uid: 78, comment: 'Should Abort', keys: ['k'], content: 'x' }),
        /not found/i,
    );
    assert.equal(calls.some((c) => c.cmd === 'world_info_engine_handle' && c.args.request?.action === 'upsert_entry'), false);

    // R2-P2-03: chat.sendMessage must not leak raw message text into commandAuditLog summary or args.
    const basePreview = createPreviewShellClient();
    const privacyStore = createNativeShellStore(basePreview);
    await privacyStore.bootstrap();
    const privacyBus = createNativeShellCommandBus(privacyStore);
    const sendRes = await privacyBus.execute('chat.sendMessage', { content: 'secret diary text' });
    assert.equal(sendRes.ok, true);
    const audit = privacyStore.getSnapshot().commandAuditLog.at(-1);
    assert.equal(audit?.command, 'chat.sendMessage');
    assert.equal(audit?.summary.includes('secret diary text'), false);
    assert.equal(JSON.stringify(audit?.args ?? {}).includes('secret diary text'), false);

    // R2-P2-03: aborting AbortController passed to commandBus.execute('chat.sendMessage', ...) triggers stopGeneration.
    const cancelledIds = [];
    let notifyStreamStarted;
    const streamStarted = new Promise((resolve) => { notifyStreamStarted = resolve; });
    let releaseStream;
    const abortClient = createPreviewShellClient();
    const wrappedAbortClient = {
        ...abortClient,
        streamChatCompletion: async (_input, handlers) => {
            handlers.onStart?.('gen_abort_r2');
            notifyStreamStarted();
            await new Promise((resolve) => { releaseStream = resolve; });
            return { status: 'cancelled', generationId: 'gen_abort_r2', text: '' };
        },
        cancelGeneration: async (generationId) => {
            cancelledIds.push(generationId);
            releaseStream?.();
            return { stopped: true };
        },
    };
    const abortStore = createNativeShellStore(wrappedAbortClient);
    await abortStore.bootstrap();
    let stopCalled = 0;
    const spiedStore = {
        ...abortStore,
        stopGeneration: () => {
            stopCalled += 1;
            return abortStore.stopGeneration();
        },
    };
    const abortBus = createNativeShellCommandBus(spiedStore);
    const controller = new AbortController();
    const execPromise = abortBus.execute('chat.sendMessage', { content: 'abort me now' }, { signal: controller.signal });
    await streamStarted;
    controller.abort();
    const abortResult = await execPromise;
    assert.ok(stopCalled >= 1, 'aborting AbortController must trigger store.stopGeneration()');
    assert.ok(cancelledIds.includes('gen_abort_r2'), 'stopGeneration must cancel active generation stream');
    assert.equal(abortResult.ok, false);
});

test('R3-P0-01a: concurrent adjacent deleteMessage(0) + deleteMessage(1) rejects stale epoch even with positional fallback IDs', async () => {
    const baseClient = createPreviewShellClient();
    const wrappedClient = {
        ...baseClient,
        loadChatMessages: async (avatar, fileName, maxLines) => {
            const payload = await baseClient.loadChatMessages(avatar, fileName, maxLines);
            return {
                ...payload,
                messages: payload.messages.map((m) => ({
                    ...m,
                    id: `${payload.stableChatId}:floor-${m.messageId}`,
                })),
            };
        },
    };
    const store = createNativeShellStore(wrappedClient);
    await store.bootstrap();

    const initialSnap = store.getSnapshot();
    assert.equal(initialSnap.messages.length, 3);
    const [, m1, m2] = initialSnap.messages.map((m) => m.content);
    for (const msg of initialSnap.messages) {
        assert.equal(msg.id, `${initialSnap.stableChatId}:floor-${msg.messageId}`);
    }

    const [res0, res1] = await Promise.allSettled([store.deleteMessage(0), store.deleteMessage(1)]);
    assert.equal(res0.status, 'fulfilled');
    assert.equal(res1.status, 'rejected');
    const errMsg = res1.reason instanceof Error ? res1.reason.message : String(res1.reason ?? '');
    assert.match(errMsg, /epoch|conflict|stale|shifted|changed|mutat/i);

    assert.equal(store.getSnapshot().isMutatingMessages, false);
    assert.equal(store.getSnapshot().messages.length, 2);
    assert.deepEqual(store.getSnapshot().messages.map((m) => m.content), [m1, m2]);

    const reloaded = await baseClient.loadChatMessages('lin-qinghe.png', '2026-12-20@clocktower-snow.jsonl');
    assert.deepEqual(reloaded.messages.map((m) => m.content), [m1, m2]);
});

test('R3-P0-01b: bridge concurrent deleteChatMessages([0]) + deleteChatMessages([0]) rejects second call via runSerializedChatMutation', async () => {
    const client = createPreviewShellClient();
    const store = createNativeShellStore(client);
    await store.bootstrap();

    const snap = store.getSnapshot();
    assert.equal(snap.messages.length, 3);
    const [, m1, m2] = snap.messages.map((m) => m.content);
    const ctx = {
        chatRef: { kind: 'character', characterId: 'lin-qinghe', fileName: '2026-12-20@clocktower-snow.jsonl' },
        stableChatId: snap.stableChatId ?? '',
    };

    const bridge = createBridgeAdapter(client, {
        getState: store.getSnapshot,
        runSerializedChatMutation: (action, fn, opts) => store.runSerializedChatMutation(action, fn, opts),
    });

    const [res0, res1] = await Promise.allSettled([
        bridge.deleteChatMessages(ctx, [0]),
        bridge.deleteChatMessages(ctx, [0]),
    ]);
    assert.equal(res0.status, 'fulfilled');
    assert.deepEqual(res0.value, { deleted: 1 });
    assert.equal(res1.status, 'rejected');
    const errMsg = res1.reason instanceof Error ? res1.reason.message : String(res1.reason ?? '');
    assert.match(errMsg, /epoch|conflict|stale|shifted|changed|mutat|in progress/i);

    const after = await client.loadChatMessages('lin-qinghe.png', '2026-12-20@clocktower-snow.jsonl');
    assert.equal(after.messages.length, 2);
    assert.deepEqual(after.messages.map((m) => m.content), [m1, m2]);
});

test('R3-P1-01: cancelGeneration during start_compiled_chat_completion_stream compile phase never calls read_generation_stream', async () => {
    const calls = [];
    let compileResolved = false;
    let notifyCompileStarted;
    const compileStarted = new Promise((resolve) => { notifyCompileStarted = resolve; });
    let resolveCompile;
    const compileDeferred = new Promise((resolve) => { resolveCompile = resolve; });

    const tauriClient = createNativeShellClient({
        invoke: async (cmd, args = {}) => {
            calls.push({ cmd, args, afterCompile: compileResolved });
            if (cmd === 'start_compiled_chat_completion_stream') {
                notifyCompileStarted();
                await compileDeferred;
                return {
                    streamId: args.streamId,
                    effectiveStateId: 'st_r3_p1_01',
                    provenance: { totalTokens: 64, pieces: [] },
                };
            }
            if (cmd === 'read_generation_stream') {
                return {
                    status: 'done',
                    events: [
                        { type: 'chunk', seq: 1, data: '{"choices":[{"delta":{"content":"must not be read"}}]}' },
                        { type: 'done', seq: 2 },
                    ],
                };
            }
            if (cmd === 'close_generation_stream') return true;
            if (cmd === 'cancel_generation') return true;
            return {};
        },
    });

    let capturedStreamId = '';
    const tokens = [];
    const streamPromise = tauriClient.streamChatCompletion(
        {
            context: {
                chatRef: { kind: 'character', characterId: 'lin', fileName: 'c.jsonl' },
                stableChatId: 'sc_r3_p1_01',
                characterId: 'lin',
                characterName: 'Lin',
            },
            messages: [],
            userPrompt: 'stop during compile',
            mode: 'chat',
        },
        {
            onStart: (id) => { capturedStreamId = id; },
            onToken: (delta) => { tokens.push(delta); },
        },
    );

    await compileStarted;
    assert.ok(capturedStreamId.length > 0, 'onStart must emit streamId before compile finishes');

    await tauriClient.cancelGeneration(capturedStreamId);
    compileResolved = true;
    resolveCompile();

    const result = await streamPromise;
    assert.equal(result.status, 'cancelled');
    assert.equal(result.generationId, capturedStreamId);
    assert.equal(tokens.length, 0);
    assert.equal(
        calls.filter((c) => c.cmd === 'read_generation_stream').length,
        0,
        'read_generation_stream call count must be strictly 0 when cancelled during compile',
    );
    const postCompileCloseCalls = calls.filter((c) => c.afterCompile && c.cmd === 'close_generation_stream');
    assert.ok(postCompileCloseCalls.length >= 1, 'must close newly compiled stream after compile resolves');
    assert.deepEqual(postCompileCloseCalls.at(-1)?.args, {
        streamId: capturedStreamId,
        discardPending: true,
    });
});

test('R3-P1-03: buildCanonicalSandboxMirror isolates exact floor and swipe message variable scopes (floor 1 vs floor 10)', async () => {
    const client = createPreviewShellClient();
    const store = createNativeShellStore(client);
    await store.bootstrap();

    const baseState = store.getSnapshot();
    const stableChatId = baseState.stableChatId;
    assert.ok(stableChatId);

    const keyF1S0 = `message:${stableChatId}:1:0`;
    const keyF1S1 = `message:${stableChatId}:1:1`;
    const keyF10S0 = `message:${stableChatId}:10:0`;
    const stateWithMsgVars = {
        ...baseState,
        scopedVariables: {
            ...baseState.scopedVariables,
            [keyF1S0]: { scope: 'message', scopeKey: keyF1S0, revision: 1, variables: { floor: 1, tag: 'f1s0' }, stateId: null, error: null, loaded: true },
            [keyF1S1]: { scope: 'message', scopeKey: keyF1S1, revision: 2, variables: { floor: 1, tag: 'f1s1' }, stateId: null, error: null, loaded: true },
            [keyF10S0]: { scope: 'message', scopeKey: keyF10S0, revision: 3, variables: { floor: 10, tag: 'f10s0' }, stateId: null, error: null, loaded: true },
        },
    };

    const mirrorF1S0 = buildCanonicalSandboxMirror(stateWithMsgVars, { messageId: 1, swipeId: 0 });
    assert.deepEqual(mirrorF1S0.variables.message, { floor: 1, tag: 'f1s0' });

    const mirrorF1S1 = buildCanonicalSandboxMirror(stateWithMsgVars, { messageId: 1, swipeId: 1 });
    assert.deepEqual(mirrorF1S1.variables.message, { floor: 1, tag: 'f1s1' });

    const mirrorF10S0 = buildCanonicalSandboxMirror(stateWithMsgVars, { messageId: 10, swipeId: 0 });
    assert.deepEqual(mirrorF10S0.variables.message, { floor: 10, tag: 'f10s0' });
});

test('R3-P1-05: strict Entry::Occupied Assistant Tools mock supports concurrent mount -> dispose (unregister) -> remount with zero conflicts', async () => {
    const client = createPreviewShellClient();
    const store = createNativeShellStore(client);
    await store.bootstrap();
    const bus = createNativeShellCommandBus(store);
    const bridge = createBridgeAdapter(client, { getState: store.getSnapshot });

    const registry = new Map();
    const toolsApi = {
        register: async (def, handler) => {
            await Promise.resolve();
            const id = `extension/${def.extensionId}:${def.name}`;
            if (registry.has(id)) {
                throw new Error('tool_already_registered');
            }
            registry.set(id, { def, handler, enabled: true });
        },
        unregister: async (id) => {
            await Promise.resolve();
            registry.delete(id);
        },
        setEnabled: async (id, enabled) => {
            await Promise.resolve();
            const entry = registry.get(id);
            if (entry) entry.enabled = enabled;
        },
        list: async () => ({ tools: Array.from(registry.keys()), diagnostics: [] }),
    };

    const host1 = createNativeRuntimeHost({ store, client, bridge, commandBus: bus, container: null, toolsApi });
    const st1 = await host1.ready();
    assert.equal(st1.assistantToolsRegistered, true);
    assert.equal(st1.disposeSemantics, 'unregistered');
    assert.equal(registry.size, st1.registeredToolIds.length);
    assert.ok(registry.size > 0);

    // Trigger concurrent dispose + immediate remount (React StrictMode pattern).
    const dispose1 = host1.dispose();
    const host2 = createNativeRuntimeHost({ store, client, bridge, commandBus: bus, container: null, toolsApi });
    const [, st2] = await Promise.all([dispose1, host2.ready()]);
    assert.equal(st2.assistantToolsRegistered, true);
    assert.equal(st2.assistantToolsError, null);
    assert.equal(st2.disposeSemantics, 'unregistered');
    assert.equal(registry.size, st2.registeredToolIds.length);

    await host2.dispose();
    assert.equal(registry.size, 0);
});

test('R3-P2-01: switching WorldInfo book invalidates in-flight slow search from previous book', async () => {
    const baseClient = createPreviewShellClient();
    let notifySearchStarted;
    const searchStarted = new Promise((resolve) => { notifySearchStarted = resolve; });
    let releaseSlowSearch;
    const slowSearchGate = new Promise((resolve) => { releaseSlowSearch = resolve; });
    let resolvedBookAHits = [];

    const wrappedClient = {
        ...baseClient,
        searchWorldInfo: async (query, opts) => {
            if (opts?.books?.includes('星渊钟楼设定集')) {
                notifySearchStarted();
                await slowSearchGate;
                resolvedBookAHits = await baseClient.searchWorldInfo(query, opts);
                return resolvedBookAHits;
            }
            return baseClient.searchWorldInfo(query, opts);
        },
    };

    const store = createNativeShellStore(wrappedClient);
    await store.bootstrap();
    assert.equal(store.getSnapshot().selectedWorldBook, '星渊钟楼设定集');

    const slowSearch = store.searchWorldInfo('钟楼');
    await searchStarted;

    await store.selectWorldBook('Orbital Station Veridian');
    releaseSlowSearch();
    await slowSearch;

    assert.ok(
        resolvedBookAHits.some((hit) => hit.book === '星渊钟楼设定集'),
        'book A search must produce hits so stale overwrite protection is exercised',
    );
    const snap = store.getSnapshot();
    assert.equal(snap.selectedWorldBook, 'Orbital Station Veridian');
    assert.equal(
        snap.worldSearchHits.some((hit) => hit.book === '星渊钟楼设定集'),
        false,
        'worldSearchHits must not contain stale hits from previous WorldInfo book',
    );
});

test('R3-P0-02: commitGenerationMessage partial_state_committed error disables Retry and enables Reload Chat', async () => {
    const baseClient = createPreviewShellClient();
    const wrappedClient = {
        ...baseClient,
        commitGenerationMessage: async () => {
            throw new Error('generation_commit.partial_state_committed: disk full');
        },
    };
    const store = createNativeShellStore(wrappedClient);
    await store.bootstrap();

    await assert.rejects(store.sendMessage('test partial'), /partial_state_committed/);
    const snap = store.getSnapshot();
    assert.equal(snap.isGenerating, false);
    assert.equal(snap.canRetryLastMessage, false);
    assert.equal(snap.needsChatReload, true);
    assert.match(snap.error ?? '', /partial_state_committed/);
});

test('R4-P0-01: structural delete with failed post-delete hydrate locks out stale Store and Bridge retries until refreshActiveChat succeeds', async () => {
    const baseClient = createPreviewShellClient();
    let failNextLoadAfterDelete = false;
    let backendDeleteSingleCalls = 0;
    let backendDeleteBatchCalls = 0;

    const wrappedClient = {
        ...baseClient,
        deleteChatMessage: async (ctx, messageId) => {
            backendDeleteSingleCalls += 1;
            await baseClient.deleteChatMessage(ctx, messageId);
            failNextLoadAfterDelete = true;
        },
        deleteChatMessages: async (ctx, ids) => {
            backendDeleteBatchCalls += 1;
            return baseClient.deleteChatMessages(ctx, ids);
        },
        loadChatMessages: async (avatar, fileName, maxLines) => {
            if (failNextLoadAfterDelete) {
                failNextLoadAfterDelete = false;
                throw new Error('SQLite busy during reload');
            }
            return baseClient.loadChatMessages(avatar, fileName, maxLines);
        },
    };

    const store = createNativeShellStore(wrappedClient);
    await store.bootstrap();

    const initialSnap = store.getSnapshot();
    assert.equal(initialSnap.messages.length, 3);
    assert.equal(initialSnap.indexAuthoritative, true);
    assert.equal(initialSnap.needsChatReload, false);
    const [, m1, m2] = initialSnap.messages.map((m) => m.content);
    const chatFile = initialSnap.selectedChatFile ?? '2026-12-20@clocktower-snow.jsonl';

    await assert.rejects(store.deleteMessage(0), /SQLite busy during reload/);
    assert.equal(backendDeleteSingleCalls, 1);

    // Immediately after failed post-delete hydration, indices must be marked non-authoritative and reload required.
    const staleSnap = store.getSnapshot();
    assert.equal(staleSnap.indexAuthoritative, false);
    assert.equal(staleSnap.needsChatReload, true);

    const ctx = {
        chatRef: { kind: 'character', characterId: 'lin-qinghe', fileName: chatFile },
        stableChatId: initialSnap.stableChatId ?? '',
    };
    const bridge = createBridgeAdapter(wrappedClient, {
        getState: store.getSnapshot,
        runSerializedChatMutation: (action, fn, opts) => store.runSerializedChatMutation(action, fn, opts),
    });

    // Both Store and Bridge retries must reject cleanly WITHOUT hitting the backend delete commands.
    await assert.rejects(store.deleteMessage(0), /authoritative|reload|stale/i);
    await assert.rejects(bridge.deleteChatMessages(ctx, [0]), /authoritative|reload|stale/i);
    assert.equal(backendDeleteSingleCalls, 1, 'store stale retry must not invoke backend deleteChatMessage');
    assert.equal(backendDeleteBatchCalls, 0, 'bridge stale retry must not invoke backend deleteChatMessages');

    // Refreshing the active chat restores authoritative indices and exact surviving [M1, M2].
    await store.refreshActiveChat();
    const refreshedSnap = store.getSnapshot();
    assert.equal(refreshedSnap.indexAuthoritative, true);
    assert.equal(refreshedSnap.needsChatReload, false);
    assert.equal(refreshedSnap.isMutatingMessages, false);
    assert.deepEqual(refreshedSnap.messages.map((m) => m.content), [m1, m2]);

    const backendAfter = await baseClient.loadChatMessages('lin-qinghe.png', chatFile);
    assert.deepEqual(backendAfter.messages.map((m) => m.content), [m1, m2]);
});

test('R4-P1-01: serialized Rust CommandError objects on commit_native_generation_message disable Retry, set needsChatReload, and preserve error text', async () => {
    const runCommandErrorCase = async (prompt, commitRejection, expectedErrorRe) => {
        const persistedMessages = [
            {
                id: 'floor-0',
                messageId: 0,
                role: 'assistant',
                name: '林清禾',
                content: 'Opening floor',
                swipes: ['Opening floor'],
                swipeId: 0,
                sendDate: '2026-12-20 22:00',
                stateId: 'st_init',
            },
        ];
        let commitCalls = 0;

        const invoke = async (cmd, args = {}) => {
            if (cmd === 'wait_for_backend_ready') return null;
            if (cmd === 'get_all_characters') {
                return [{ avatar: 'lin-qinghe.png', name: '林清禾', description: 'desc', first_mes: 'Opening floor', chat_size: 100 }];
            }
            if (cmd === 'list_chat_summaries') {
                return [{ file_name: 'r4-p1-01.jsonl', chat_id: 'sc_r4_p1_01', preview: 'Opening floor', message_count: persistedMessages.length, date: 1700000000000 }];
            }
            if (cmd === 'read_chat_tail_window') {
                return {
                    fileName: 'r4-p1-01.jsonl',
                    stableChatId: 'sc_r4_p1_01',
                    workspaceKey: 'chat_r4_p1_01',
                    totalMessages: persistedMessages.length,
                    startIndex: 0,
                    hasMoreBefore: false,
                    activeStateId: 'st_init',
                    messages: persistedMessages.map((m) => ({ ...m, swipes: m.swipes.slice() })),
                };
            }
            if (cmd === 'tavern_helper_handle') {
                const action = args.request?.action;
                if (action === 'create_chat_messages') {
                    const incoming = Array.isArray(args.request?.messages) ? args.request.messages : [];
                    for (const msg of incoming) {
                        const nextId = persistedMessages.length;
                        const text = typeof msg.message === 'string' ? msg.message : '';
                        persistedMessages.push({
                            id: `floor-${nextId}`,
                            messageId: nextId,
                            role: msg.role ?? 'user',
                            name: msg.name ?? '调查员',
                            content: text,
                            swipes: [text],
                            swipeId: 0,
                            sendDate: '2026-12-20 22:01',
                            stateId: 'st_init',
                        });
                    }
                    return [];
                }
                if (action === 'get_variables') {
                    return { scope: 'chat', scopeKey: 'chat:sc_r4_p1_01', revision: 1, variables: {}, stateId: 'st_init' };
                }
                if (action === 'list_active_scripts') return [];
                return {};
            }
            if (cmd === 'start_compiled_chat_completion_stream') {
                return {
                    streamId: args.streamId,
                    effectiveStateId: 'st_compiled_r4',
                    provenance: { totalTokens: 32, pieces: [] },
                };
            }
            if (cmd === 'read_generation_stream') {
                return {
                    status: 'done',
                    events: [
                        { type: 'chunk', seq: 1, data: '{"choices":[{"delta":{"content":"Assistant reply"}}]}' },
                        { type: 'done', seq: 2 },
                    ],
                };
            }
            if (cmd === 'close_generation_stream') return true;
            if (cmd === 'commit_native_generation_message') {
                commitCalls += 1;
                return Promise.reject(commitRejection);
            }
            if (cmd === 'world_info_engine_handle') return [];
            if (cmd === 'get_sillytavern_settings') return {};
            if (cmd === 'chat_state_handle') return args.request?.action === 'list_states' ? [] : {};
            if (cmd === 'agent_profile_handle') return { profiles: [] };
            if (cmd === 'agent_run_handle') return { runs: [] };
            if (cmd === 'agent_session_handle') return { sessions: [], activeRuns: [] };
            if (cmd === 'mcp_handle') return { servers: [] };
            if (cmd === 'llm_connection_handle') return { connections: [] };
            if (cmd === 'sync_handle') return args.request?.action === 'lan_get_status' ? {} : [];
            if (cmd === 'get_tauritavern_settings') {
                return {
                    perf_profile: 'auto',
                    chat_virtualization_enabled: true,
                    cold_swipes_enabled: true,
                    codemirror_editor_enabled: true,
                    generation_notifications_enabled: true,
                    allow_keys_exposure: false,
                };
            }
            return {};
        };

        const tauriClient = createNativeShellClient({ invoke });
        assert.equal(tauriClient.mode, 'tauri');
        const store = createNativeShellStore(tauriClient);
        await store.bootstrap();
        assert.equal(store.getSnapshot().bootstrapStatus, 'ready');

        await assert.rejects(store.sendMessage(prompt));
        assert.equal(commitCalls, 1);

        const snap = store.getSnapshot();
        assert.equal(snap.isGenerating, false);
        assert.equal(snap.canRetryLastMessage, false);
        assert.equal(snap.needsChatReload, true);
        assert.match(snap.error ?? '', expectedErrorRe);
        assert.equal((snap.error ?? '').includes('Unexpected Native Shell error'), false);

        await assert.rejects(store.retryLastMessage(), /cannot retry|reload/i);
        assert.equal(commitCalls, 1);
    };

    // Case A: Rust CommandError::InternalServerError externally-tagged plain object.
    await runCommandErrorCase(
        'case A',
        { InternalServerError: 'generation_commit.partial_state_committed: disk full' },
        /partial_state_committed/,
    );

    // Case B: Rust CommandError::Conflict externally-tagged plain object.
    await runCommandErrorCase(
        'case B',
        { Conflict: 'Chat changed concurrently during generation; reload chat before retrying' },
        /changed concurrently/,
    );
});

test('R4-P2-01: buildCanonicalSandboxMirror preserves committed tail floor lastMessageId and latestMessage during continue/regenerate streaming', async () => {
    const client = createPreviewShellClient();
    const store = createNativeShellStore(client);
    await store.bootstrap();

    const baseState = store.getSnapshot();
    const stableChatId = baseState.stableChatId;
    assert.ok(stableChatId);
    assert.equal(baseState.messages.length, 3);

    const floor1 = baseState.messages[1];
    const floor2 = baseState.messages[2];
    assert.ok(floor1 && floor2);
    assert.equal(floor2.messageId, 2);
    assert.equal(floor2.id.startsWith('ast-stream-'), false);

    const keyF1 = `message:${stableChatId}:1:${floor1.swipeId}`;
    const keyF2 = `message:${stableChatId}:2:${floor2.swipeId}`;
    const streamingState = {
        ...baseState,
        isGenerating: true,
        streamingMessageId: floor2.id,
        scopedVariables: {
            ...baseState.scopedVariables,
            [keyF1]: { scope: 'message', scopeKey: keyF1, revision: 1, variables: { floor: 1, tag: 'f1' }, stateId: null, error: null, loaded: true },
            [keyF2]: { scope: 'message', scopeKey: keyF2, revision: 2, variables: { floor: 2, tag: 'f2-committed' }, stateId: null, error: null, loaded: true },
        },
    };

    const mirror = buildCanonicalSandboxMirror(streamingState);
    assert.equal(mirror.lastMessageId, 2);
    assert.deepEqual(mirror.variables.latestMessage, { floor: 2, tag: 'f2-committed' });
    assert.deepEqual(mirror.variables.message, { floor: 2, tag: 'f2-committed' });
    assert.equal(mirror.chat.length, 3);
    assert.equal(mirror.chat[2]?.message_id, 2);

    // Projecting an earlier floor while committed tail floor #2 is streaming must also keep lastMessageId=2 and latestMessage=floor #2.
    const floor0Mirror = buildCanonicalSandboxMirror(streamingState, { messageId: 0, swipeId: 0 });
    assert.equal(floor0Mirror.lastMessageId, 2);
    assert.deepEqual(floor0Mirror.variables.latestMessage, { floor: 2, tag: 'f2-committed' });
});

test('R5-P0-01: stale refreshActiveChat resolving after deleteMessage(0) must not regress chatRevision or resurrect M0', async () => {
    const baseClient = createPreviewShellClient();
    let interceptNextLoad = false;
    let notifyStaleCaptured;
    const staleCaptured = new Promise((resolve) => { notifyStaleCaptured = resolve; });
    let releaseStaleRefresh;
    const staleRefreshGate = new Promise((resolve) => { releaseStaleRefresh = resolve; });
    let capturedStaleRevision = null;
    let capturedStaleCount = 0;

    const wrappedClient = {
        ...baseClient,
        loadChatMessages: async (avatar, fileName, maxLines) => {
            if (interceptNextLoad) {
                interceptNextLoad = false;
                const staleSnapshot = await baseClient.loadChatMessages(avatar, fileName, maxLines);
                capturedStaleRevision = staleSnapshot.chatRevision;
                capturedStaleCount = staleSnapshot.messages.length;
                notifyStaleCaptured();
                await staleRefreshGate;
                return staleSnapshot;
            }
            return baseClient.loadChatMessages(avatar, fileName, maxLines);
        },
    };

    const store = createNativeShellStore(wrappedClient);
    await store.bootstrap();

    const initialSnap = store.getSnapshot();
    assert.equal(initialSnap.messages.length, 3);
    assert.equal(initialSnap.chatRevision, 1);
    assert.equal(initialSnap.indexAuthoritative, true);
    const [, m1, m2] = initialSnap.messages.map((m) => m.content);
    const chatFile = initialSnap.selectedChatFile ?? '2026-12-20@clocktower-snow.jsonl';

    // Step 1: start refreshActiveChat() paused with the pre-delete snapshot (chatRevision=1, [M0, M1, M2]).
    interceptNextLoad = true;
    const staleRefresh = store.refreshActiveChat();
    await staleCaptured;
    assert.equal(capturedStaleRevision, 1);
    assert.equal(capturedStaleCount, 3);

    // Step 2: delete floor #0 (M0) while the stale refresh is paused.
    await store.deleteMessage(0);
    const afterDelete1 = store.getSnapshot();
    assert.deepEqual(afterDelete1.messages.map((m) => m.content), [m1, m2]);
    assert.equal(afterDelete1.chatRevision, 2);
    assert.equal(afterDelete1.indexAuthoritative, true);
    assert.equal(afterDelete1.needsChatReload, false);

    // Step 3: release the stale refresh snapshot and let it finish.
    releaseStaleRefresh();
    await staleRefresh;

    // Step 4: store must keep [M1, M2] and chatRevision=2 without resurrecting M0.
    const afterStale = store.getSnapshot();
    assert.deepEqual(afterStale.messages.map((m) => m.content), [m1, m2]);
    assert.equal(afterStale.chatRevision, 2);
    assert.equal(afterStale.indexAuthoritative, true);
    assert.equal(afterStale.needsChatReload, false);

    // Step 5: deleting floor #0 now deletes M1, leaving [M2].
    await store.deleteMessage(0);
    const afterDelete2 = store.getSnapshot();
    assert.deepEqual(afterDelete2.messages.map((m) => m.content), [m2]);
    assert.equal(afterDelete2.chatRevision, 3);
    assert.equal(afterDelete2.indexAuthoritative, true);

    const backendFinal = await baseClient.loadChatMessages('lin-qinghe.png', chatFile);
    assert.deepEqual(backendFinal.messages.map((m) => m.content), [m2]);
    assert.equal(backendFinal.chatRevision, 3);
});

test('R5-P1-01: arbitrary InternalServerError on commit_native_generation_message disables Retry, marks index non-authoritative, and requires Reload', async () => {
    const persistedMessages = [
        {
            id: 'floor-0',
            messageId: 0,
            role: 'assistant',
            name: '林清禾',
            content: 'Opening floor',
            swipes: ['Opening floor'],
            swipeId: 0,
            sendDate: '2026-12-20 22:00',
            stateId: 'st_init',
        },
    ];
    let chatRevision = 1;
    let commitCalls = 0;

    const invoke = async (cmd, args = {}) => {
        if (cmd === 'wait_for_backend_ready') return null;
        if (cmd === 'get_all_characters') {
            return [{ avatar: 'lin-qinghe.png', name: '林清禾', description: 'desc', first_mes: 'Opening floor', chat_size: 100 }];
        }
        if (cmd === 'list_chat_summaries') {
            return [{ file_name: 'r5-p1-01.jsonl', chat_id: 'sc_r5_p1_01', preview: 'Opening floor', message_count: persistedMessages.length, date: 1700000000000 }];
        }
        if (cmd === 'read_chat_tail_window') {
            return {
                fileName: 'r5-p1-01.jsonl',
                stableChatId: 'sc_r5_p1_01',
                workspaceKey: 'chat_r5_p1_01',
                totalMessages: persistedMessages.length,
                startIndex: 0,
                hasMoreBefore: false,
                chatRevision,
                activeStateId: 'st_init',
                messages: persistedMessages.map((m) => ({ ...m, swipes: m.swipes.slice() })),
            };
        }
        if (cmd === 'tavern_helper_handle') {
            const action = args.request?.action;
            if (action === 'create_chat_messages') {
                const incoming = Array.isArray(args.request?.messages) ? args.request.messages : [];
                for (const msg of incoming) {
                    const nextId = persistedMessages.length;
                    const text = typeof msg.message === 'string' ? msg.message : '';
                    persistedMessages.push({
                        id: `floor-${nextId}`,
                        messageId: nextId,
                        role: msg.role ?? 'user',
                        name: msg.name ?? '调查员',
                        content: text,
                        swipes: [text],
                        swipeId: 0,
                        sendDate: '2026-12-20 22:01',
                        stateId: 'st_init',
                    });
                }
                chatRevision += 1;
                return [];
            }
            if (action === 'get_variables') {
                return { scope: 'chat', scopeKey: 'chat:sc_r5_p1_01', revision: 1, variables: {}, stateId: 'st_init' };
            }
            if (action === 'list_active_scripts') return [];
            return {};
        }
        if (cmd === 'start_compiled_chat_completion_stream') {
            return {
                streamId: args.streamId,
                effectiveStateId: 'st_compiled_r5',
                provenance: { totalTokens: 32, pieces: [] },
            };
        }
        if (cmd === 'read_generation_stream') {
            return {
                status: 'done',
                events: [
                    { type: 'chunk', seq: 1, data: '{"choices":[{"delta":{"content":"Assistant reply"}}]}' },
                    { type: 'done', seq: 2 },
                ],
            };
        }
        if (cmd === 'close_generation_stream') return true;
        if (cmd === 'commit_native_generation_message') {
            commitCalls += 1;
            return Promise.reject({ InternalServerError: 'Failed to load chat for generation commit: database busy' });
        }
        if (cmd === 'world_info_engine_handle') return [];
        if (cmd === 'get_sillytavern_settings') return {};
        if (cmd === 'chat_state_handle') return args.request?.action === 'list_states' ? [] : {};
        if (cmd === 'agent_profile_handle') return { profiles: [] };
        if (cmd === 'agent_run_handle') return { runs: [] };
        if (cmd === 'agent_session_handle') return { sessions: [], activeRuns: [] };
        if (cmd === 'mcp_handle') return { servers: [] };
        if (cmd === 'llm_connection_handle') return { connections: [] };
        if (cmd === 'sync_handle') return args.request?.action === 'lan_get_status' ? {} : [];
        if (cmd === 'get_tauritavern_settings') {
            return {
                perf_profile: 'auto',
                chat_virtualization_enabled: true,
                cold_swipes_enabled: true,
                codemirror_editor_enabled: true,
                generation_notifications_enabled: true,
                allow_keys_exposure: false,
            };
        }
        return {};
    };

    const tauriClient = createNativeShellClient({ invoke });
    assert.equal(tauriClient.mode, 'tauri');
    const store = createNativeShellStore(tauriClient);
    await store.bootstrap();
    assert.equal(store.getSnapshot().bootstrapStatus, 'ready');

    await assert.rejects(store.sendMessage('hi'));
    assert.equal(commitCalls, 1);

    const snap = store.getSnapshot();
    assert.equal(snap.isGenerating, false);
    assert.equal(snap.canRetryLastMessage, false);
    assert.equal(snap.needsChatReload, true);
    assert.equal(snap.indexAuthoritative, false);
    assert.match(snap.error ?? '', /Failed to load chat for generation commit: database busy/);
    assert.equal((snap.error ?? '').includes('Unexpected Native Shell error'), false);

    await assert.rejects(store.retryLastMessage(), /cannot retry|reload/i);
    assert.equal(commitCalls, 1);
});

test('R6-P0-01: concurrent refreshActiveChat during deleteMessage structural hydrate cannot supersede hydrate or unlock stale indices', async () => {
    const baseClient = createPreviewShellClient();
    let loadCount = 0;
    let deleteCallCount = 0;
    let gateConcurrentRefresh = true;
    let capturedDeleteHydrateRevision = null;
    let capturedDeleteHydrateContents = [];

    let notifyBackendDeleteDone;
    const backendDeleteDone = new Promise((resolve) => { notifyBackendDeleteDone = resolve; });
    let notifyDeleteHydrateInFlight;
    const deleteHydrateInFlight = new Promise((resolve) => { notifyDeleteHydrateInFlight = resolve; });
    let releaseDeleteHydrate;
    const deleteHydrateGate = new Promise((resolve) => { releaseDeleteHydrate = resolve; });
    let releaseConcurrentRefresh;
    const concurrentRefreshGate = new Promise((resolve) => { releaseConcurrentRefresh = resolve; });

    const wrappedClient = {
        ...baseClient,
        deleteChatMessage: async (ctx, messageId) => {
            deleteCallCount += 1;
            const res = await baseClient.deleteChatMessage(ctx, messageId);
            if (deleteCallCount === 1) notifyBackendDeleteDone();
            return res;
        },
        loadChatMessages: async (avatar, fileName, maxLines) => {
            loadCount += 1;
            const callNo = loadCount;
            if (callNo === 2) {
                const postDeleteSnapshot = await baseClient.loadChatMessages(avatar, fileName, maxLines);
                capturedDeleteHydrateRevision = postDeleteSnapshot.chatRevision;
                capturedDeleteHydrateContents = postDeleteSnapshot.messages.map((m) => m.content);
                notifyDeleteHydrateInFlight();
                await deleteHydrateGate;
                return postDeleteSnapshot;
            }
            if (callNo === 3 && gateConcurrentRefresh) {
                const refreshSnapshot = await baseClient.loadChatMessages(avatar, fileName, maxLines);
                await concurrentRefreshGate;
                return refreshSnapshot;
            }
            return baseClient.loadChatMessages(avatar, fileName, maxLines);
        },
    };

    try {
        const store = createNativeShellStore(wrappedClient);
        await store.bootstrap();

        const initialSnap = store.getSnapshot();
        assert.equal(loadCount, 1);
        assert.equal(initialSnap.messages.length, 3);
        assert.equal(initialSnap.chatRevision, 1);
        assert.equal(initialSnap.indexAuthoritative, true);
        const [m0Text, m1Text, m2Text] = initialSnap.messages.map((m) => m.content);
        assert.ok(m0Text && m1Text && m2Text && m0Text !== m1Text && m1Text !== m2Text);
        const avatar = initialSnap.selectedCharacterAvatar ?? 'lin-qinghe.png';
        const chatFile = initialSnap.selectedChatFile ?? '2026-12-20@clocktower-snow.jsonl';

        // Trigger deleteMessage(0) and wait until backend delete has completed and load #2 is paused in flight.
        const delPromise = store.deleteMessage(0);
        await Promise.all([backendDeleteDone, deleteHydrateInFlight]);
        assert.equal(deleteCallCount, 1);
        assert.equal(capturedDeleteHydrateRevision, 2);
        assert.deepEqual(capturedDeleteHydrateContents, [m1Text, m2Text]);

        // Stale indices must already be locked out after backend delete; concurrent refreshActiveChat must not unlock them or supersede load #2.
        assert.equal(store.getSnapshot().indexAuthoritative, false);
        const refreshPromise = store.refreshActiveChat();
        await new Promise((resolve) => setTimeout(resolve, 0));
        assert.equal(store.getSnapshot().indexAuthoritative, false);

        // Release structural hydrate (load #2) and await delPromise BEFORE releasing any concurrent refresh.
        releaseDeleteHydrate();
        await delPromise;

        const afterDelete1 = store.getSnapshot();
        assert.deepEqual(afterDelete1.messages.map((m) => m.content), [m1Text, m2Text]);
        assert.equal(afterDelete1.chatRevision, 2);
        assert.equal(afterDelete1.indexAuthoritative, true);
        assert.equal(afterDelete1.isMutatingMessages, false);
        assert.equal(afterDelete1.needsChatReload, false);

        // Release concurrent refresh (if invoked) and confirm store remains authoritative at rev 2.
        releaseConcurrentRefresh();
        await refreshPromise;
        gateConcurrentRefresh = false;

        const afterRefresh = store.getSnapshot();
        assert.deepEqual(afterRefresh.messages.map((m) => m.content), [m1Text, m2Text]);
        assert.equal(afterRefresh.chatRevision, 2);
        assert.equal(afterRefresh.indexAuthoritative, true);
        assert.equal(afterRefresh.isMutatingMessages, false);
        assert.equal(afterRefresh.needsChatReload, false);
        assert.equal(deleteCallCount, 1);

        const backendBeforeSecondDelete = await baseClient.loadChatMessages(avatar, chatFile);
        assert.deepEqual(backendBeforeSecondDelete.messages.map((m) => m.content), [m1Text, m2Text]);
        assert.equal(backendBeforeSecondDelete.chatRevision, 2);

        // Second deleteMessage(0) intentionally deletes the displayed M1, leaving only [m2Text] in both store and backend.
        await store.deleteMessage(0);
        assert.equal(deleteCallCount, 2);

        const afterDelete2 = store.getSnapshot();
        assert.deepEqual(afterDelete2.messages.map((m) => m.content), [m2Text]);
        assert.equal(afterDelete2.messages.length, 1);
        assert.equal(afterDelete2.chatRevision, 3);
        assert.equal(afterDelete2.indexAuthoritative, true);
        assert.equal(afterDelete2.isMutatingMessages, false);
        assert.equal(afterDelete2.needsChatReload, false);

        const backendFinal = await baseClient.loadChatMessages(avatar, chatFile);
        assert.deepEqual(backendFinal.messages.map((m) => m.content), [m2Text]);
        assert.equal(backendFinal.messages.length, 1);
        assert.equal(backendFinal.chatRevision, 3);
    } finally {
        releaseDeleteHydrate();
        releaseConcurrentRefresh();
    }
});

test('R4-5 Management IPC Contracts: character staging/create/import, LLM+secret, regex character<->scoped, quick replies, TT-Sync v2, and window insets', async () => {
    const calls = [];
    let failImportOnce = false;
    const stagedPath = '/tmp/staged/card with spaces.json';

    const tauriClient = createNativeShellClient({
        invoke: async (cmd, args, options) => {
            calls.push({ cmd, args, options });
            if (cmd === 'create_character') {
                return { avatar: 'seraphina.png', name: 'Seraphina', description: 'Created', first_mes: 'Hello!' };
            }
            if (cmd === 'stage_file_begin') return { file_path: stagedPath, chunk_size: 4 };
            if (cmd === 'stage_file_chunk') return 4;
            if (cmd === 'stage_file_finish') return { ok: true };
            if (cmd === 'stage_file_discard') return null;
            if (cmd === 'pick_import_files') {
                return [
                    { path: '/tmp/picked/alpha.json', name: 'alpha.json' },
                    { path: '/tmp/picked/BETA.PNG', name: 'BETA.PNG' },
                ];
            }
            if (cmd === 'import_character') {
                if (failImportOnce) {
                    failImportOnce = false;
                    throw new Error('Corrupt character card');
                }
                return { character: { avatar: 'hero.png', name: 'Hero', description: 'Imported', first_mes: 'Hi' } };
            }
            if (cmd === 'secret_handle' && args?.request?.action === 'write') return { id: 'sec_openai_1' };
            if (cmd === 'llm_connection_handle' && args?.request?.action === 'save') return { ok: true };
            if (cmd === 'tavern_helper_handle' && args?.request?.action === 'get_tavern_regexes') {
                return [{ id: 'rx1', scriptName: 'Relics', findRegex: '/a/g', replaceString: 'b', trimStrings: [], placement: [2], disabled: false, markdownOnly: true, promptOnly: false, runOnEdit: false, substituteRegex: 0, minDepth: null, maxDepth: null, scope: 'scoped' }];
            }
            if (cmd === 'tavern_helper_handle' && args?.request?.action === 'replace_tavern_regexes') {
                return (args.request.regexes ?? []).map((r) => ({ ...r, scope: args.request.scope }));
            }
            if (cmd === 'save_quick_reply_set' || cmd === 'delete_quick_reply_set') return null;
            if (cmd === 'sync_pairing_handle' && args?.request?.action === 'tt_pair') {
                return { server_device_id: 'tt-srv-99', server_device_name: 'Cloud Relay' };
            }
            if (cmd === 'sync_handle' && args?.request?.action === 'get_dataset_catalog') {
                return { policy_version: 2, default_dataset_ids: ['settings.core', 'character.cards'] };
            }
            if (cmd === 'sync_handle' && (args?.request?.action === 'tt_pull' || args?.request?.action === 'tt_push')) {
                return { job: { id: `job_${args.request.action}` }, result: { status: 'completed', summary: { files_total: 4, bytes_total: 8192, files_deleted: 1 }, message: null } };
            }
            if (cmd === 'get_window_snapshot') {
                return { insets: { top: 90, right: 30, bottom: 102, left: 15 }, scale: 3, width: 1170, height: 2532, revision: 4 };
            }
            return {};
        },
    });

    // 1. create_character V2 card payload.
    const created = await tauriClient.createCharacter({ name: 'Seraphina', firstMes: 'Hello!', primaryLorebook: 'Clocktower', fileName: 'seraphina.png' });
    assert.equal(created.name, 'Seraphina');
    const createCall = calls.find((c) => c.cmd === 'create_character');
    assert.equal(createCall?.args?.dto?.file_name, 'seraphina.png');
    assert.equal(createCall?.args?.dto?.primary_lorebook, 'Clocktower');
    const parsedCard = JSON.parse(createCall?.args?.dto?.card_json ?? '{}');
    assert.equal(parsedCard.spec, 'chara_card_v2');
    assert.equal(parsedCard.data?.name, 'Seraphina');
    assert.equal(parsedCard.data?.first_mes, 'Hello!');
    assert.equal(parsedCard.data?.extensions?.world, 'Clocktower');

    // 2. stage_file_begin/chunk/finish + import_character (and stage_file_discard on error).
    const payload = new TextEncoder().encode('{"name":1}');
    const imported = await tauriClient.importCharacterBytes({ fileName: 'hero.json', bytes: payload });
    assert.equal(imported.name, 'Hero');
    assert.deepEqual(calls.find((c) => c.cmd === 'stage_file_begin')?.args, {
        dto: { kind: 'character-card', preferred_extension: 'json', size: payload.byteLength },
    });
    const chunkCalls = calls.filter((c) => c.cmd === 'stage_file_chunk');
    assert.equal(chunkCalls.length, 3);
    assert.deepEqual(chunkCalls.map((c) => c.options?.headers), [
        { 'file-path': encodeURIComponent(stagedPath), offset: '0' },
        { 'file-path': encodeURIComponent(stagedPath), offset: '4' },
        { 'file-path': encodeURIComponent(stagedPath), offset: '8' },
    ]);
    assert.deepEqual(calls.find((c) => c.cmd === 'stage_file_finish')?.args, { filePath: stagedPath, expectedSize: payload.byteLength });
    assert.deepEqual(calls.find((c) => c.cmd === 'import_character')?.args, { dto: { file_path: stagedPath, preserve_file_name: null } });

    const pngBytes = Uint8Array.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
    await tauriClient.importCharacterBytes({ fileName: 'HERO.PNG', bytes: pngBytes });
    const stageBegins = calls.filter((c) => c.cmd === 'stage_file_begin');
    assert.deepEqual(stageBegins.at(-1)?.args, {
        dto: { kind: 'character-card', preferred_extension: 'png', size: pngBytes.byteLength },
    });
    const importCallsAfterPng = calls.filter((c) => c.cmd === 'import_character');
    assert.deepEqual(importCallsAfterPng.at(-1)?.args, { dto: { file_path: stagedPath, preserve_file_name: null } });

    const picked = await tauriClient.pickAndImportCharacters();
    assert.equal(picked.length, 2);
    const pickedImportCalls = calls.filter((c) => c.cmd === 'import_character').slice(-2);
    assert.deepEqual(pickedImportCalls.map((c) => c.args), [
        { dto: { file_path: '/tmp/picked/alpha.json', preserve_file_name: null } },
        { dto: { file_path: '/tmp/picked/BETA.PNG', preserve_file_name: null } },
    ]);

    failImportOnce = true;
    await assert.rejects(tauriClient.importCharacterBytes({ fileName: 'bad.json', bytes: payload }), /Corrupt character card/);
    assert.deepEqual(calls.find((c) => c.cmd === 'stage_file_discard')?.args, { filePath: stagedPath });

    // 3. secret_handle:write + llm_connection_handle:save.
    const writtenSecret = await tauriClient.writeSecret({ key: 'api_key_openai', value: 'sk-fresh-123', label: 'Fresh OpenAI' });
    assert.deepEqual(writtenSecret, { id: 'sec_openai_1', key: 'api_key_openai', label: 'Fresh OpenAI' });
    assert.deepEqual(calls.find((c) => c.cmd === 'secret_handle')?.args, {
        request: { action: 'write', dto: { key: 'api_key_openai', value: 'sk-fresh-123', label: 'Fresh OpenAI' } },
    });
    await tauriClient.saveLlmConnection({
        id: 'fresh-openai', displayName: 'Fresh OpenAI',
        provider: { chatCompletionSource: 'openai' }, endpoint: {},
        auth: { secretRef: { key: 'api_key_openai', id: 'sec_openai_1', labelSnapshot: 'Fresh OpenAI' } },
    });
    assert.deepEqual(calls.find((c) => c.cmd === 'llm_connection_handle')?.args, {
        request: {
            action: 'save',
            dto: {
                connection: {
                    schemaVersion: 1, kind: 'tauritavern.llmConnection',
                    id: 'fresh-openai', displayName: 'Fresh OpenAI',
                    provider: { chatCompletionSource: 'openai' }, endpoint: {},
                    auth: { secretRef: { key: 'api_key_openai', id: 'sec_openai_1', labelSnapshot: 'Fresh OpenAI' } },
                },
            },
        },
    });

    // 4. tavern_helper_handle:{get_tavern_regexes,replace_tavern_regexes} with 'character' <-> 'scoped' mapping.
    const ctx = { stableChatId: 'sc-1', characterId: 'seraphina' };
    const listedRegexes = await tauriClient.listRegexScripts(ctx, 'character');
    assert.equal(listedRegexes[0]?.scope, 'character');
    assert.deepEqual(
        calls.find((c) => c.cmd === 'tavern_helper_handle' && c.args?.request?.action === 'get_tavern_regexes')?.args,
        { request: { action: 'get_tavern_regexes', context: ctx, query: { scope: 'scoped' } } },
    );
    const replacedRegexes = await tauriClient.replaceRegexScripts(ctx, 'character', listedRegexes);
    assert.equal(replacedRegexes[0]?.scope, 'character');
    const replaceRegexCall = calls.find((c) => c.cmd === 'tavern_helper_handle' && c.args?.request?.action === 'replace_tavern_regexes');
    assert.equal(replaceRegexCall?.args?.request?.scope, 'scoped');

    // 5. save_quick_reply_set / delete_quick_reply_set.
    await tauriClient.saveQuickReplySet({ name: 'CombatQR', qrList: [{ id: 1, label: 'Strike', message: 'Slash!' }] });
    const saveQrCall = calls.find((c) => c.cmd === 'save_quick_reply_set');
    const parsedQr = JSON.parse(saveQrCall?.args?.json ?? '{}');
    assert.equal(parsedQr.name, 'CombatQR');
    assert.equal(parsedQr.qrList?.[0]?.label, 'Strike');
    await tauriClient.deleteQuickReplySet('CombatQR');
    assert.deepEqual(calls.find((c) => c.cmd === 'delete_quick_reply_set')?.args, { name: 'CombatQR' });

    // 6. sync_pairing_handle:tt_pair + sync_handle:{tt_pull,tt_push} with PascalCase SyncMode.
    const pairedServerId = await tauriClient.pairTtSyncServer('ttsync://relay.local/pair?token=xyz', 'zh-CN');
    assert.equal(pairedServerId, 'tt-srv-99');
    assert.deepEqual(calls.find((c) => c.cmd === 'sync_pairing_handle')?.args, {
        request: { action: 'tt_pair', pairUri: 'ttsync://relay.local/pair?token=xyz', locale: 'zh-CN' },
    });
    const pullRes = await tauriClient.runTtSync({ direction: 'pull', serverDeviceId: 'tt-srv-99', mode: 'incremental' });
    assert.equal(pullRes.status, 'completed');
    assert.equal(pullRes.filesTotal, 4);
    assert.equal(pullRes.filesDeleted, 1);
    const pullCall = calls.find((c) => c.cmd === 'sync_handle' && c.args?.request?.action === 'tt_pull');
    assert.deepEqual(pullCall?.args, {
        request: {
            action: 'tt_pull', serverDeviceId: 'tt-srv-99', mode: 'Incremental',
            options: { selection: { policy_version: 2, dataset_ids: ['settings.core', 'character.cards'] }, overwrite_policy: 'exact', require_bundle_zstd: false },
        },
    });
    await tauriClient.runTtSync({ direction: 'push', serverDeviceId: 'tt-srv-99', mode: 'mirror' });
    const pushCall = calls.find((c) => c.cmd === 'sync_handle' && c.args?.request?.action === 'tt_push');
    assert.equal(pushCall?.args?.request?.mode, 'Mirror');

    // 7. get_window_snapshot physical-to-CSS inset scaling.
    const winSnap = await tauriClient.getWindowSnapshot();
    assert.deepEqual(winSnap, { top: 30, right: 10, bottom: 34, left: 5, scale: 3, width: 1170, height: 2532, revision: 4 });
});

test('P2-02: NativeShellApp.tsx and layout.css wire env(safe-area-inset-*) and --tt-safe-* CSS variables', async () => {
    const appSource = await readFile(path.join(REPO_ROOT, 'src/scripts/tauri/ui/native-shell/NativeShellApp.tsx'), 'utf8');
    const layoutCss = await readFile(path.join(REPO_ROOT, 'src/scripts/tauri/ui/native-shell/styles/layout.css'), 'utf8');

    assert.match(appSource, /client\.getWindowSnapshot\(\)/);
    assert.match(appSource, /tt-window-changed/);
    for (const side of ['top', 'right', 'bottom', 'left']) {
        assert.match(appSource, new RegExp(`'--tt-safe-${side}'`), `NativeShellApp.tsx must assign --tt-safe-${side}`);
        assert.match(layoutCss, new RegExp(`env\\(safe-area-inset-${side}`), `layout.css must reference env(safe-area-inset-${side})`);
        assert.match(layoutCss, new RegExp(`var\\(--tt-safe-${side}`), `layout.css must reference var(--tt-safe-${side})`);
    }
});

test('R3-1 Wire & Preview Contracts: lossless LLM advanced fields + createOnly, and lossless QuickReply entry unknown fields', async () => {
    const calls = [];
    const wireLlmConnection = {
        schemaVersion: 1,
        kind: 'tauritavern.llmConnection',
        id: 'adv-custom-route',
        displayName: 'Advanced Route',
        description: 'Full contract check',
        provider: { chatCompletionSource: 'custom', customApiFormat: 'claude_messages' },
        endpoint: {
            baseUrl: 'https://relay.example.test/v1',
            sourceSpecific: { custom_region: 'ap-east-1', custom_flag: true },
        },
        auth: {
            secretRef: { key: 'api_key_custom', id: 'sec-adv-1', labelSnapshot: 'Advanced Key' },
        },
        routing: {
            reverseProxy: { url: 'https://proxy.example.test/v1' },
        },
        adapterHints: {
            promptPostProcessing: 'merge',
            customIncludeHeaders: '{"X-App":"TauriTavern"}',
            customIncludeBody: '{"seed":7}',
            customExcludeBody: '["frequency_penalty"]',
            claudePromptCaching: 'enabled',
            openaiResponsesMode: 'websocket',
        },
        capabilities: {
            streaming: 'supported',
            toolCalling: 'supported',
        },
    };
    const wireQuickReplySet = {
        name: 'CommunityQR',
        version: 2,
        disableSend: false,
        placeBeforeInput: false,
        injectInput: false,
        color: '#2255aa',
        onlyBorderColor: false,
        customSetExtra: 'keep-set-field',
        qrList: [
            {
                id: 1,
                label: 'Roll Initiative',
                title: 'Roll d20',
                message: '/roll 1d20',
                showLabel: true,
                preventAutoExecute: true,
                isHidden: false,
                icon: 'fa-solid fa-dice-d20',
                contextList: [{ setName: 'CombatQR', isChained: true }],
                executeOnStartup: true,
                automationId: 'auto-combat-01',
                customMeta: { priority: 9, tags: ['combat', 'macro'] },
            },
        ],
    };

    const tauriClient = createNativeShellClient({
        invoke: async (cmd, args) => {
            calls.push({ cmd, args });
            if (cmd === 'llm_connection_handle' && args?.request?.action === 'load') {
                return { connection: wireLlmConnection };
            }
            if (cmd === 'llm_connection_handle' && args?.request?.action === 'save') {
                return { ok: true };
            }
            if (cmd === 'get_sillytavern_settings') {
                return JSON.stringify({ quickReplyPresets: [wireQuickReplySet] });
            }
            if (cmd === 'save_quick_reply_set') return null;
            return {};
        },
    });

    // 1. loadLlmConnection -> saveLlmConnection preserves all advanced fields and forwards createOnly: true.
    const loadedLlm = await tauriClient.loadLlmConnection('adv-custom-route');
    assert.ok(loadedLlm);
    assert.deepEqual(loadedLlm.endpoint?.sourceSpecific, wireLlmConnection.endpoint.sourceSpecific);
    assert.deepEqual(loadedLlm.routing, wireLlmConnection.routing);
    assert.deepEqual(loadedLlm.adapterHints, wireLlmConnection.adapterHints);
    assert.deepEqual(loadedLlm.capabilities, wireLlmConnection.capabilities);
    assert.deepEqual(loadedLlm.auth, wireLlmConnection.auth);

    await tauriClient.saveLlmConnection({ ...loadedLlm, displayName: 'Advanced Route Renamed' }, { createOnly: true });
    const saveLlmCall = calls.find((c) => c.cmd === 'llm_connection_handle' && c.args?.request?.action === 'save');
    assert.equal(saveLlmCall?.args?.request?.dto?.createOnly, true);
    assert.deepEqual(saveLlmCall?.args?.request?.dto?.connection, {
        ...wireLlmConnection,
        displayName: 'Advanced Route Renamed',
    });

    // 2. listQuickReplySets -> saveQuickReplySet preserves unknown per-entry fields (and never leaks a nested `raw` key).
    const loadedSets = await tauriClient.listQuickReplySets();
    assert.equal(loadedSets.length, 1);
    const loadedEntry = loadedSets[0]?.qrList[0];
    assert.ok(loadedEntry?.raw);
    assert.equal(loadedEntry.raw?.icon, 'fa-solid fa-dice-d20');
    assert.deepEqual(loadedEntry.raw?.contextList, [{ setName: 'CombatQR', isChained: true }]);
    assert.equal(loadedEntry.raw?.executeOnStartup, true);
    assert.deepEqual(loadedEntry.raw?.customMeta, { priority: 9, tags: ['combat', 'macro'] });

    await tauriClient.saveQuickReplySet({
        ...loadedSets[0],
        qrList: [{ ...loadedEntry, label: 'Roll Initiative (Edited)', message: '/roll 1d20+2' }],
    });
    const saveQrCall = calls.find((c) => c.cmd === 'save_quick_reply_set');
    const savedQrJson = JSON.parse(saveQrCall?.args?.json ?? '{}');
    assert.equal(savedQrJson.customSetExtra, 'keep-set-field');
    assert.equal(savedQrJson.qrList[0].label, 'Roll Initiative (Edited)');
    assert.equal(savedQrJson.qrList[0].message, '/roll 1d20+2');
    assert.equal(savedQrJson.qrList[0].icon, 'fa-solid fa-dice-d20');
    assert.deepEqual(savedQrJson.qrList[0].contextList, [{ setName: 'CombatQR', isChained: true }]);
    assert.equal(savedQrJson.qrList[0].executeOnStartup, true);
    assert.equal(savedQrJson.qrList[0].automationId, 'auto-combat-01');
    assert.deepEqual(savedQrJson.qrList[0].customMeta, { priority: 9, tags: ['combat', 'macro'] });
    assert.equal('raw' in savedQrJson.qrList[0], false);

    // 3. Preview fixture: createOnly conflict rejection + lossless LLM & QuickReply round-trip.
    const preview = createPreviewShellClient();
    const seededVertex = await preview.loadLlmConnection('conn-vertex');
    assert.ok(seededVertex);
    assert.equal(seededVertex.endpoint?.sourceSpecific?.vertexai_region, 'us-central1');
    assert.deepEqual(seededVertex.routing, { reverseProxy: { preset: 'studio-gateway' } });
    assert.equal(seededVertex.adapterHints?.promptPostProcessing, 'semi');
    assert.equal(seededVertex.capabilities?.toolCalling, 'supported');

    await assert.rejects(
        preview.saveLlmConnection({ ...seededVertex, displayName: 'Should Fail' }, { createOnly: true }),
        /already exists|conflict/i,
    );
    const unchangedVertex = await preview.loadLlmConnection('conn-vertex');
    assert.equal(unchangedVertex?.displayName, 'Vertex AI Express');

    await preview.saveLlmConnection({ ...seededVertex, displayName: 'Vertex AI Express v2' });
    const updatedVertex = await preview.loadLlmConnection('conn-vertex');
    assert.equal(updatedVertex?.displayName, 'Vertex AI Express v2');
    assert.deepEqual(updatedVertex?.endpoint?.sourceSpecific, seededVertex.endpoint?.sourceSpecific);
    assert.deepEqual(updatedVertex?.routing, seededVertex.routing);
    assert.deepEqual(updatedVertex?.adapterHints, seededVertex.adapterHints);
    assert.deepEqual(updatedVertex?.capabilities, seededVertex.capabilities);

    const previewQrs = await preview.listQuickReplySets();
    const combatQr = previewQrs.find((s) => s.name === 'CombatQR');
    assert.ok(combatQr?.qrList[0]?.raw);
    assert.equal(combatQr.qrList[0].raw?.icon, 'fa-solid fa-dice-d20');
    assert.equal(combatQr.qrList[0].raw?.automationId, 'auto-combat-01');
    await preview.saveQuickReplySet({
        ...combatQr,
        qrList: [{ ...combatQr.qrList[0], label: 'Power Strike' }, ...combatQr.qrList.slice(1)],
    });
    const reloadedCombat = (await preview.listQuickReplySets()).find((s) => s.name === 'CombatQR');
    assert.equal(reloadedCombat?.qrList[0]?.label, 'Power Strike');
    assert.equal(reloadedCombat?.qrList[0]?.raw?.icon, 'fa-solid fa-dice-d20');
    assert.deepEqual(reloadedCombat?.qrList[0]?.raw?.contextList, [{ setName: 'CombatQR', isChained: true }]);
    assert.equal(reloadedCombat?.qrList[0]?.raw?.executeOnStartup, true);
    assert.equal(reloadedCombat?.qrList[0]?.raw?.automationId, 'auto-combat-01');
});

test('R3-P1-01: Atomic LLM save forwards secret in llm_connection_handle:save and preview rejects conflicts without mutating active secrets', async () => {
    const calls = [];
    const tauriClient = createNativeShellClient({
        invoke: async (cmd, args) => {
            calls.push({ cmd, args });
            if (cmd === 'llm_connection_handle' && args?.request?.action === 'save') {
                return null;
            }
            return {};
        },
    });

    await tauriClient.saveLlmConnection(
        {
            id: 'atomic-openai',
            displayName: 'Atomic OpenAI',
            provider: { chatCompletionSource: 'openai' },
            endpoint: {},
            auth: {},
        },
        {
            createOnly: true,
            secret: { key: 'api_key_openai', value: 'sk-atomic-wire-123', label: 'Atomic OpenAI' },
        },
    );

    assert.equal(calls.filter((c) => c.cmd === 'secret_handle').length, 0);
    const saveCall = calls.find((c) => c.cmd === 'llm_connection_handle' && c.args?.request?.action === 'save');
    assert.deepEqual(saveCall?.args, {
        request: {
            action: 'save',
            dto: {
                connection: {
                    schemaVersion: 1,
                    kind: 'tauritavern.llmConnection',
                    id: 'atomic-openai',
                    displayName: 'Atomic OpenAI',
                    provider: { chatCompletionSource: 'openai' },
                    endpoint: {},
                    auth: {},
                },
                createOnly: true,
                secret: {
                    key: 'api_key_openai',
                    value: 'sk-atomic-wire-123',
                    label: 'Atomic OpenAI',
                },
            },
        },
    });

    // Preview fixture: duplicate createOnly with secret MUST reject without mutating readSecretState() or active secret.
    const preview = createPreviewShellClient();
    const seededSecret = await preview.writeSecret({
        key: 'api_key_vertexai',
        value: 'sk-vertex-existing-active',
        label: 'Existing Vertex Active',
    });
    const secretsBeforeConflict = await preview.readSecretState();

    const existingVertex = await preview.loadLlmConnection('conn-vertex');
    assert.ok(existingVertex);

    await assert.rejects(
        preview.saveLlmConnection(
            { ...existingVertex, displayName: 'Conflicting Vertex', auth: {} },
            {
                createOnly: true,
                secret: { key: 'api_key_vertexai', value: 'sk-must-not-write', label: 'Conflicting Vertex' },
            },
        ),
        /already exists|conflict/i,
    );

    const secretsAfterConflict = await preview.readSecretState();
    assert.deepEqual(secretsAfterConflict, secretsBeforeConflict);
    const vertexSlotAfterConflict = secretsAfterConflict['api_key_vertexai'] ?? [];
    assert.equal(
        vertexSlotAfterConflict.find((entry) => entry.active)?.id,
        seededSecret.id,
        'existing active secret must remain active after conflicted createOnly save',
    );
    assert.equal((await preview.loadLlmConnection('conn-vertex'))?.displayName, 'Vertex AI Express');

    // Preview fixture: blank secret.value or secret.key rejects before mutating secrets or connections.
    await assert.rejects(
        preview.saveLlmConnection(
            {
                id: 'blank-secret-conn',
                displayName: 'Blank Secret',
                provider: { chatCompletionSource: 'openai' },
                endpoint: {},
                auth: {},
            },
            { createOnly: true, secret: { key: 'api_key_openai', value: '   ' } },
        ),
        /secret_value_required/i,
    );
    assert.equal(await preview.loadLlmConnection('blank-secret-conn'), null);
    assert.deepEqual(await preview.readSecretState(), secretsBeforeConflict);

    // Preview fixture: successful atomic create writes secret and binds auth.secretRef to active entry.
    await preview.saveLlmConnection(
        {
            id: 'vertex-fresh-atomic',
            displayName: 'Vertex Fresh Atomic',
            provider: { chatCompletionSource: 'vertexai' },
            endpoint: {},
            auth: {},
        },
        {
            createOnly: true,
            secret: { key: 'api_key_vertexai', value: 'sk-vertex-brand-new-999', label: 'Vertex Fresh' },
        },
    );
    const savedFresh = await preview.loadLlmConnection('vertex-fresh-atomic');
    const secretsAfterCreate = await preview.readSecretState();
    const activeAfterCreate = (secretsAfterCreate['api_key_vertexai'] ?? []).find((entry) => entry.active);
    assert.ok(activeAfterCreate);
    assert.notEqual(activeAfterCreate.id, seededSecret.id);
    assert.deepEqual(savedFresh?.auth.secretRef, {
        key: 'api_key_vertexai',
        id: activeAfterCreate.id,
        labelSnapshot: 'Vertex Fresh',
    });
});
