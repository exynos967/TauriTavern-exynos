import assert from 'node:assert/strict';
import test from 'node:test';
import { createInvokeBroker } from '../src/tauri/main/brokers/invoke-broker.js';
import {
    FULL_DATA_IMPORT_INVALIDATIONS,
    createHostInvokePolicies,
    getInvalidatedCacheCommands,
    resolveSyncAppliedInvalidatedCommands,
} from '../src/tauri/main/kernel/invokes/invoke-policies.js';
import {
    FRONTEND_SYNC_APPLIED_EVENT,
    SYNC_APPLIED_QUEUE_KEY,
    SYNC_APPLIED_READY_KEY,
    TAURI_SYNC_APPLIED_EVENT,
    createSyncAppliedDispatcher,
    installSyncAppliedBridge,
    normalizeSyncAppliedPayload,
    registerSyncAppliedConsumer,
} from '../src/tauri/main/bootstrap/sync-applied-bridge.js';
import {
    classifySyncAppliedScopes,
    installSyncAppliedReconciler,
} from '../src/scripts/core/sync-applied-reconciler.js';
import { AGENT_RUN_STATE_CHANGED_EVENT } from '../src/scripts/tauritavern/agent/agent-run-controller.js';
import { createSyncReloadState } from '../src/scripts/tauri/setting/setting-panel/sync-reload-state.js';
import {
    isSyncReloadPending,
    registerSyncReloadPreparer,
    resetSyncReloadStateForTests,
    setRemoteSyncReloadPending,
} from '../src/scripts/tauri/setting/setting-panel/sync-reload-state.js';
import {
    cancelPendingGlobalVariablesSaves,
    createDebouncedGlobalVariablesPersister,
    registerGlobalVariablesCanceller,
} from '../src/scripts/tauri/setting/global-variables-persistence.js';

function createFakeWindow() {
    /** @type {Map<string, Set<(event: any) => void>>} */
    const listeners = new Map();
    /** @type {any[]} */
    const dispatched = [];

    class FakeCustomEvent {
        constructor(type, options = {}) {
            this.type = type;
            this.detail = options.detail;
        }
    }

    const fakeWindow = {
        CustomEvent: FakeCustomEvent,
        addEventListener(type, listener) {
            if (!listeners.has(type)) {
                listeners.set(type, new Set());
            }
            listeners.get(type).add(listener);
        },
        removeEventListener(type, listener) {
            listeners.get(type)?.delete(listener);
        },
        dispatchEvent(event) {
            dispatched.push(event);
            for (const listener of Array.from(listeners.get(event.type) ?? [])) {
                listener(event);
            }
            return true;
        },
    };

    return {
        window: fakeWindow,
        dispatched,
        listenerCount(type) {
            return listeners.get(type)?.size ?? 0;
        },
    };
}

function createFakeEventSource() {
    /** @type {Map<string, Set<(...args: any[]) => void>>} */
    const handlers = new Map();
    return {
        on(event, listener) {
            if (!handlers.has(event)) {
                handlers.set(event, new Set());
            }
            handlers.get(event).add(listener);
        },
        removeListener(event, listener) {
            handlers.get(event)?.delete(listener);
        },
        emit(event, ...args) {
            for (const listener of Array.from(handlers.get(event) ?? [])) {
                listener(...args);
            }
        },
        listenerCount(event) {
            return handlers.get(event)?.size ?? 0;
        },
    };
}

async function flushMicrotasks(rounds = 6) {
    for (let i = 0; i < rounds; i += 1) {
        await Promise.resolve();
    }
}

let syncListenersModule;
async function loadSyncListeners() {
    globalThis.localStorage ??= { getItem: () => null };
    globalThis.navigator ??= { language: 'en' };
    syncListenersModule ??= await import('../src/scripts/tauri/setting/setting-panel/sync-listeners.js');
    return syncListenersModule;
}

test('resolveSyncAppliedInvalidatedCommands covers every scope, deduplication, full import, and unknown fail-safe', () => {
    const expectedFull = [
        'get_sillytavern_settings',
        'get_personas',
        'secret_handle',
        'get_extensions',
        'get_tauritavern_settings',
        'get_openrouter_credits',
        'get_nanogpt_credits',
        'list_recent_chat_summaries',
        'list_recent_group_chat_summaries',
        'get_character_chats_by_id',
    ];

    assert.deepEqual(FULL_DATA_IMPORT_INVALIDATIONS, expectedFull);
    assert.deepEqual(getInvalidatedCacheCommands('import_data_archive_from_picker'), expectedFull);
    assert.deepEqual(
        getInvalidatedCacheCommands('sync_handle', { request: { action: 'tt_pull' } }),
        expectedFull,
    );
    assert.deepEqual(
        getInvalidatedCacheCommands('sync_handle', { request: { action: 'lan_sync_from_device' } }),
        expectedFull,
    );

    const perScopeCases = [
        ['settings', ['get_sillytavern_settings', 'get_personas', 'get_tauritavern_settings']],
        ['presets', ['get_sillytavern_settings', 'get_personas', 'get_tauritavern_settings']],
        ['world_info', ['get_sillytavern_settings', 'get_personas', 'get_tauritavern_settings']],
        ['chats', ['list_recent_chat_summaries', 'list_recent_group_chat_summaries', 'get_character_chats_by_id']],
        ['characters', ['get_sillytavern_settings', 'get_character_chats_by_id']],
        ['secrets', ['secret_handle', 'get_openrouter_credits', 'get_nanogpt_credits']],
        ['extensions', ['get_extensions', 'get_sillytavern_settings']],
        ['mcp', ['get_extensions', 'get_sillytavern_settings']],
    ];

    for (const [scope, expectedCommands] of perScopeCases) {
        assert.deepEqual(
            resolveSyncAppliedInvalidatedCommands({ allDatasets: false, scopes: [scope] }),
            expectedCommands,
            `scope "${scope}" must invalidate exact expected commands`,
        );
    }

    // Combined scopes must deduplicate overlapping commands (e.g. get_sillytavern_settings).
    assert.deepEqual(
        resolveSyncAppliedInvalidatedCommands({
            allDatasets: false,
            scopes: ['settings', 'characters', 'extensions'],
        }),
        [
            'get_sillytavern_settings',
            'get_personas',
            'get_tauritavern_settings',
            'get_character_chats_by_id',
            'get_extensions',
        ],
    );

    // Full-dataset, missing, empty, or unknown scopes must fail safe to FULL_DATA_IMPORT_INVALIDATIONS.
    assert.deepEqual(resolveSyncAppliedInvalidatedCommands(null), expectedFull);
    assert.deepEqual(resolveSyncAppliedInvalidatedCommands(undefined), expectedFull);
    assert.deepEqual(resolveSyncAppliedInvalidatedCommands({ allDatasets: true, scopes: ['chats'] }), expectedFull);
    assert.deepEqual(resolveSyncAppliedInvalidatedCommands({ allDatasets: false, scopes: [] }), expectedFull);
    assert.deepEqual(resolveSyncAppliedInvalidatedCommands({ allDatasets: false }), expectedFull);
    assert.deepEqual(
        resolveSyncAppliedInvalidatedCommands({ allDatasets: false, scopes: ['settings', 'unknown_future_scope'] }),
        expectedFull,
    );
    assert.deepEqual(
        resolveSyncAppliedInvalidatedCommands({ allDatasets: false, scopes: [''] }),
        expectedFull,
    );
});

test('normalizeSyncAppliedPayload validates defensively and marks malformed scope entries fail-safe', () => {
    assert.equal(normalizeSyncAppliedPayload(null), null);
    assert.equal(normalizeSyncAppliedPayload(undefined), null);
    assert.equal(normalizeSyncAppliedPayload('sync'), null);
    assert.equal(normalizeSyncAppliedPayload([]), null);
    assert.equal(normalizeSyncAppliedPayload({}), null);
    assert.equal(normalizeSyncAppliedPayload({ reason: '   ' }), null);

    assert.deepEqual(
        normalizeSyncAppliedPayload({
            reason: ' tt_sync_pull ',
            datasetIds: [' settings.core ', 'settings.core', '', 42],
            allDatasets: false,
            scopes: [' settings ', 'chats', 'settings'],
            appliedAtMs: 1700000000000,
        }),
        {
            reason: 'tt_sync_pull',
            datasetIds: ['settings.core'],
            allDatasets: false,
            scopes: ['settings', 'chats'],
            appliedAtMs: 1700000000000,
        },
    );

    // Non-string/blank scope entries escalate to allDatasets: true so nothing under-invalidates.
    assert.deepEqual(
        normalizeSyncAppliedPayload({
            reason: 'lan_sync',
            datasetIds: [],
            allDatasets: false,
            scopes: ['settings', null],
            appliedAtMs: Number.NaN,
        }),
        {
            reason: 'lan_sync',
            datasetIds: [],
            allDatasets: true,
            scopes: ['settings'],
            appliedAtMs: 0,
        },
    );
});

test('dispatcher invalidates InvokeBroker immediately before consumer registration, drains queue in order, and coalesces bursts', async () => {
    const rev = {
        get_sillytavern_settings: 0,
        get_tauritavern_settings: 0,
        get_extensions: 0,
        secret_handle: 0,
        get_openrouter_credits: 0,
    };

    const broker = createInvokeBroker({
        policies: createHostInvokePolicies(),
        transport: async (command) => {
            rev[command] = (rev[command] ?? 0) + 1;
            return { rev: rev[command] };
        },
    });

    // Prime TTL caches before any sync event arrives.
    assert.equal((await broker.invoke('get_sillytavern_settings')).rev, 1);
    assert.equal((await broker.invoke('get_tauritavern_settings')).rev, 1);
    assert.equal((await broker.invoke('get_extensions')).rev, 1);
    assert.equal((await broker.invoke('secret_handle', { request: { action: 'read_state' } })).rev, 1);
    assert.equal((await broker.invoke('get_openrouter_credits')).rev, 1);

    const fake = createFakeWindow();
    const invalidatedCommands = [];
    let characterCacheInvalidations = 0;

    const dispatch = createSyncAppliedDispatcher({
        invalidateInvokeAll: (command) => {
            invalidatedCommands.push(command);
            broker.invalidateAll(command);
        },
        invalidateCharacterCache: () => {
            characterCacheInvalidations += 1;
        },
        targetWindow: fake.window,
    });

    // Event #1 arrives BEFORE consumer registration: secrets scope busts secrets/credits ONLY.
    dispatch({
        reason: 'tt_sync_pull',
        datasetIds: ['secrets.api_keys'],
        allDatasets: false,
        scopes: ['secrets'],
        appliedAtMs: 100,
    });

    assert.equal(fake.window[SYNC_APPLIED_READY_KEY], undefined);
    assert.equal(fake.window[SYNC_APPLIED_QUEUE_KEY].length, 1);
    assert.equal(characterCacheInvalidations, 0);
    // Secrets & credits cache busted immediately BEFORE consumer registration; settings/extensions still cached!
    assert.equal((await broker.invoke('secret_handle', { request: { action: 'read_state' } })).rev, 2);
    assert.equal((await broker.invoke('get_openrouter_credits')).rev, 2);
    assert.equal((await broker.invoke('get_sillytavern_settings')).rev, 1);
    assert.equal((await broker.invoke('get_extensions')).rev, 1);

    // Event #2 arrives BEFORE consumer registration: settings scope busts settings/tauritavern settings.
    dispatch({
        reason: 'lan_sync',
        datasetIds: ['settings.core'],
        allDatasets: false,
        scopes: ['settings'],
        appliedAtMs: 200,
    });

    assert.equal(fake.window[SYNC_APPLIED_QUEUE_KEY].length, 2);
    assert.equal((await broker.invoke('get_sillytavern_settings')).rev, 2);
    assert.equal((await broker.invoke('get_tauritavern_settings')).rev, 2);
    assert.equal((await broker.invoke('get_extensions')).rev, 1);

    // Register consumer: sets ready flag, drains queued events in order without overlapping runs.
    const seen = [];
    let activePasses = 0;
    let maxConcurrentPasses = 0;
    const passGates = [Promise.withResolvers(), Promise.withResolvers(), Promise.withResolvers()];
    let passIndex = 0;

    const unsubscribe = registerSyncAppliedConsumer(async (payload) => {
        activePasses += 1;
        maxConcurrentPasses = Math.max(maxConcurrentPasses, activePasses);
        const gate = passGates[passIndex++];
        seen.push(payload);
        try {
            if (gate) {
                await gate.promise;
            }
        } finally {
            activePasses -= 1;
        }
    }, fake.window);

    assert.equal(fake.window[SYNC_APPLIED_READY_KEY], true);
    assert.deepEqual(fake.window[SYNC_APPLIED_QUEUE_KEY], []);
    assert.equal(seen.length, 1);
    assert.deepEqual(seen[0].scopes, ['secrets']);
    assert.equal(seen[0].appliedAtMs, 100);

    // Finish pass #1 -> pass #2 drains queued 'settings' event in order.
    passGates[0].resolve();
    await flushMicrotasks();
    assert.equal(seen.length, 2);
    assert.deepEqual(seen[1].scopes, ['settings']);
    assert.equal(seen[1].appliedAtMs, 200);

    // While pass #2 is running, emit a 3-event live burst -> must coalesce into ONE follow-up pass!
    dispatch({
        reason: 'tt_sync_pull',
        datasetIds: ['chat.character.history'],
        allDatasets: false,
        scopes: ['chats'],
        appliedAtMs: 300,
    });
    dispatch({
        reason: 'tt_sync_pull',
        datasetIds: ['characters.cards'],
        allDatasets: false,
        scopes: ['characters'],
        appliedAtMs: 350,
    });
    dispatch({
        reason: 'import',
        datasetIds: ['world_info.books'],
        allDatasets: true,
        scopes: ['world_info'],
        appliedAtMs: 400,
    });

    assert.equal(fake.dispatched.length, 3);
    assert.equal(fake.dispatched[0].type, FRONTEND_SYNC_APPLIED_EVENT);
    assert.equal(characterCacheInvalidations, 2); // characters + allDatasets
    assert.equal(seen.length, 2); // Still waiting on pass #2; no overlap!

    passGates[1].resolve();
    await flushMicrotasks();
    assert.equal(seen.length, 3);
    assert.deepEqual(seen[2], {
        reason: 'import',
        datasetIds: ['chat.character.history', 'characters.cards', 'world_info.books'],
        allDatasets: true,
        scopes: ['chats', 'characters', 'world_info'],
        appliedAtMs: 400,
    });

    passGates[2].resolve();
    await flushMicrotasks();
    assert.equal(maxConcurrentPasses, 1);

    // Unsubscribe cleans up listener and ready flag.
    unsubscribe();
    assert.equal(fake.window[SYNC_APPLIED_READY_KEY], false);
    assert.equal(fake.listenerCount(FRONTEND_SYNC_APPLIED_EVENT), 0);
    assert.ok(invalidatedCommands.includes('get_personas'));
});

test('installSyncAppliedBridge wires Tauri event listener, bounds pre-ready queue without losing scopes, and recovers from consumer errors', async () => {
    const fake = createFakeWindow();
    let registeredEventName = null;
    let registeredHandler = null;
    let unlistened = false;

    const unlisten = await installSyncAppliedBridge(
        { invalidateInvokeAll() {} },
        {
            targetWindow: fake.window,
            listen: async (eventName, handler) => {
                registeredEventName = eventName;
                registeredHandler = handler;
                return () => {
                    unlistened = true;
                };
            },
        },
    );

    assert.equal(registeredEventName, TAURI_SYNC_APPLIED_EVENT);
    assert.equal(typeof registeredHandler, 'function');

    // Emit 40 events before consumer ready: queue must remain bounded <= 32 while preserving all scopes.
    for (let i = 0; i < 38; i += 1) {
        registeredHandler({
            payload: {
                reason: 'tt_sync_pull',
                datasetIds: [`chat.${i}`],
                allDatasets: false,
                scopes: ['chats'],
                appliedAtMs: i + 1,
            },
        });
    }
    registeredHandler({
        payload: {
            reason: 'lan_sync',
            datasetIds: ['settings.core'],
            allDatasets: false,
            scopes: ['settings'],
            appliedAtMs: 99,
        },
    });
    registeredHandler({
        payload: {
            reason: 'lan_sync',
            datasetIds: ['characters.cards'],
            allDatasets: false,
            scopes: ['characters'],
            appliedAtMs: 100,
        },
    });

    assert.equal(fake.window[SYNC_APPLIED_QUEUE_KEY].length, 32);
    const tail = fake.window[SYNC_APPLIED_QUEUE_KEY].at(-1);
    assert.ok(tail.scopes.includes('chats'));
    assert.ok(tail.scopes.includes('settings'));
    assert.ok(tail.scopes.includes('characters'));

    // First consumer invocation throws, second coalesced pass and future live event must still run!
    const processed = [];
    const errors = [];
    let callCount = 0;
    const unsubscribe = registerSyncAppliedConsumer(
        async (payload) => {
            callCount += 1;
            processed.push(payload);
            if (callCount === 1) {
                throw new Error('simulated transient reload failure');
            }
        },
        fake.window,
        {
            onError(error) {
                errors.push(error);
            },
        },
    );

    await flushMicrotasks();
    assert.equal(errors.length, 1);
    assert.match(String(errors[0]), /simulated transient reload failure/);
    assert.equal(processed.length, 2);
    assert.ok(processed[1].scopes.includes('settings'));
    assert.ok(processed[1].scopes.includes('characters'));

    // Subsequent live event still processes cleanly (queue not wedged).
    registeredHandler({
        payload: {
            reason: 'tt_sync_pull',
            datasetIds: ['mcp.servers'],
            allDatasets: false,
            scopes: ['mcp'],
            appliedAtMs: 200,
        },
    });
    await flushMicrotasks();
    assert.equal(processed.length, 3);
    assert.deepEqual(processed[2].scopes, ['mcp']);

    unsubscribe();
    unlisten();
    assert.equal(unlistened, true);
});

test('post-sync active-state reconciler cancels debounced settings, global-vars, world-info, and chat saves BEFORE reload and defers chat reload during generation', async () => {
    const fake = createFakeWindow();
    const events = createFakeEventSource();
    const eventTypes = {
        GENERATION_ENDED: 'generation_ended',
        GENERATION_STOPPED: 'generation_stopped',
        GROUP_WRAPPER_FINISHED: 'group_wrapper_finished',
    };

    // Simulate real debounced timers for settings, world-info, chat, metadata, and global variables.
    const timeline = [];
    let staleSettingsSaveFired = 0;
    let staleWorldInfoSaveFired = 0;
    let staleChatSaveFired = 0;
    let staleMetadataSaveFired = 0;
    let staleGlobalVarIpcCalls = 0;

    let settingsTimer = null;
    let worldInfoTimer = null;
    let chatTimer = null;
    let metadataTimer = null;

    const liveGlobals = { counter: 'stale-local-edit' };
    const globalVarsPersister = createDebouncedGlobalVariablesPersister({
        getVariables: () => liveGlobals,
        delayMs: 15,
        invokeTransport: async () => {
            staleGlobalVarIpcCalls += 1;
            return { variables: { counter: 'stale-local-edit' } };
        },
    });
    const unregisterGlobalCanceller = registerGlobalVariablesCanceller(() => {
        timeline.push('cancel:global_vars');
        globalVarsPersister.reset();
    });

    let generationActive = false;
    let groupGenerating = false;
    const settingsReloadGate = Promise.withResolvers();
    let settingsReloadCount = 0;
    let charactersReloadCount = 0;
    let chatReloadCount = 0;
    const errors = [];

    const dispatch = createSyncAppliedDispatcher({
        invalidateInvokeAll() {},
        targetWindow: fake.window,
    });

    const reconciler = installSyncAppliedReconciler({
        cancelPendingSettingsSave() {
            timeline.push('cancel:settings');
            if (settingsTimer !== null) {
                clearTimeout(settingsTimer);
                settingsTimer = null;
            }
        },
        cancelPendingGlobalVariablesSaves,
        cancelPendingWorldInfoSettingsSave() {
            timeline.push('cancel:world_info');
            if (worldInfoTimer !== null) {
                clearTimeout(worldInfoTimer);
                worldInfoTimer = null;
            }
        },
        cancelDebouncedChatSave() {
            timeline.push('cancel:chat');
            if (chatTimer !== null) {
                clearTimeout(chatTimer);
                chatTimer = null;
            }
        },
        cancelDebouncedMetadataSave() {
            timeline.push('cancel:metadata');
            if (metadataTimer !== null) {
                clearTimeout(metadataTimer);
                metadataTimer = null;
            }
        },
        async getSettings() {
            timeline.push('reload:settings:start');
            settingsReloadCount += 1;
            await settingsReloadGate.promise;
            liveGlobals.counter = 'synced-authoritative';
            timeline.push('reload:settings:end');
        },
        async getCharacters() {
            timeline.push('reload:characters');
            charactersReloadCount += 1;
        },
        async reloadCurrentChat() {
            timeline.push('reload:chat');
            chatReloadCount += 1;
        },
        isGenerationActive: () => generationActive || groupGenerating,
        isGroupGenerating: () => groupGenerating,
        eventSource: events,
        eventTypes,
        targetWindow: fake.window,
        onError(error, stage) {
            errors.push({ error, stage });
        },
    });

    try {
        // 1. Arm ALL pending debounced saves with very short timers (15ms) so any failure to cancel
        // synchronously BEFORE `await getSettings()` would fire during the awaited IPC!
        settingsTimer = setTimeout(() => { staleSettingsSaveFired += 1; }, 15);
        worldInfoTimer = setTimeout(() => { staleWorldInfoSaveFired += 1; }, 15);
        chatTimer = setTimeout(() => { staleChatSaveFired += 1; }, 15);
        metadataTimer = setTimeout(() => { staleMetadataSaveFired += 1; }, 15);
        globalVarsPersister.recordSet('counter', 'stale-local-edit');
        assert.equal(globalVarsPersister.hasDirty(), true);

        // Trigger a full sync while idle.
        dispatch({
            reason: 'import',
            datasetIds: ['settings.core', 'chat.character.history', 'characters.cards'],
            allDatasets: true,
            scopes: ['settings', 'chats', 'characters'],
            appliedAtMs: 1000,
        });

        // All cancellations MUST have run synchronously BEFORE `reload:settings:start`!
        assert.deepEqual(timeline, [
            'cancel:settings',
            'cancel:global_vars',
            'cancel:world_info',
            'cancel:chat',
            'cancel:metadata',
            'reload:settings:start',
        ]);
        assert.equal(globalVarsPersister.hasDirty(), false);

        // Wait longer than the 15ms debounce window while `getSettings()` is still awaiting IPC.
        await new Promise((resolve) => setTimeout(resolve, 40));
        assert.equal(staleSettingsSaveFired, 0, 'cancelled settings debounce must NEVER fire');
        assert.equal(staleWorldInfoSaveFired, 0, 'cancelled world-info settings debounce must NEVER fire');
        assert.equal(staleChatSaveFired, 0, 'cancelled chat debounce must NEVER fire');
        assert.equal(staleMetadataSaveFired, 0, 'cancelled metadata debounce must NEVER fire');
        assert.equal(staleGlobalVarIpcCalls, 0, 'cancelled global variables debounce must NEVER fire');

        // Resolve settings reload -> characters & chat reload complete.
        settingsReloadGate.resolve();
        await flushMicrotasks();
        assert.equal(settingsReloadCount, 1);
        assert.equal(charactersReloadCount, 1);
        assert.equal(chatReloadCount, 1);
        assert.equal(liveGlobals.counter, 'synced-authoritative');
        assert.equal(reconciler.isPendingChatReload(), false);

        // 2. Secrets-only scope does not reload settings/characters/chats.
        dispatch({
            reason: 'tt_sync_pull',
            datasetIds: ['secrets.api_keys'],
            allDatasets: false,
            scopes: ['secrets'],
            appliedAtMs: 1100,
        });
        await flushMicrotasks();
        assert.equal(settingsReloadCount, 1);
        assert.equal(charactersReloadCount, 1);
        assert.equal(chatReloadCount, 1);

        // 3. Active single-character generation defers chat reload until GENERATION_ENDED.
        generationActive = true;
        chatTimer = setTimeout(() => { staleChatSaveFired += 1; }, 15);
        dispatch({
            reason: 'tt_sync_pull',
            datasetIds: ['chat.character.history'],
            allDatasets: false,
            scopes: ['chats'],
            appliedAtMs: 1200,
        });
        await flushMicrotasks();
        assert.equal(chatReloadCount, 1, 'must NOT disrupt active generation DOM');
        assert.equal(reconciler.isPendingChatReload(), true);
        await new Promise((resolve) => setTimeout(resolve, 30));
        assert.equal(staleChatSaveFired, 0, 'debounced chat save must still be cancelled even when reload is deferred');

        // Normal generation end clears active flag and emits GENERATION_ENDED -> deferred reload runs once.
        generationActive = false;
        events.emit(eventTypes.GENERATION_ENDED);
        await flushMicrotasks();
        assert.equal(chatReloadCount, 2);
        assert.equal(reconciler.isPendingChatReload(), false);

        // 4. Back-to-back GENERATION_ENDED + GENERATION_STOPPED (as in stopGeneration()) MUST stay deferred
        // while `generationActive` is still unwinding, then trigger only ONE reload once generation becomes inactive.
        generationActive = true;
        dispatch({
            reason: 'lan_sync',
            datasetIds: ['chat.character.history'],
            allDatasets: false,
            scopes: ['chats'],
            appliedAtMs: 1300,
        });
        await flushMicrotasks();
        assert.equal(reconciler.isPendingChatReload(), true);
        events.emit(eventTypes.GENERATION_ENDED);
        events.emit(eventTypes.GENERATION_STOPPED);
        await flushMicrotasks();
        assert.equal(chatReloadCount, 2, 'GENERATION_STOPPED must NOT bypass isGenerationActive()');
        assert.equal(reconciler.isPendingChatReload(), true);

        generationActive = false;
        reconciler.notifyGenerationStateChanged();
        await flushMicrotasks();
        assert.equal(chatReloadCount, 3);
        assert.equal(reconciler.isPendingChatReload(), false);

        // 5. Group chat multi-turn generation stays deferred across intermediate GENERATION_ENDED until GROUP_WRAPPER_FINISHED.
        groupGenerating = true;
        dispatch({
            reason: 'tt_sync_pull',
            datasetIds: ['chat.group.history'],
            allDatasets: false,
            scopes: ['chats'],
            appliedAtMs: 1400,
        });
        await flushMicrotasks();
        assert.equal(reconciler.isPendingChatReload(), true);
        events.emit(eventTypes.GENERATION_ENDED);
        await flushMicrotasks();
        assert.equal(chatReloadCount, 3, 'intermediate group turn end must NOT reload chat prematurely');
        assert.equal(reconciler.isPendingChatReload(), true);

        groupGenerating = false;
        events.emit(eventTypes.GROUP_WRAPPER_FINISHED);
        await flushMicrotasks();
        assert.equal(chatReloadCount, 4);
        assert.equal(reconciler.isPendingChatReload(), false);
        assert.deepEqual(errors, []);
    } finally {
        if (settingsTimer !== null) clearTimeout(settingsTimer);
        if (worldInfoTimer !== null) clearTimeout(worldInfoTimer);
        if (chatTimer !== null) clearTimeout(chatTimer);
        if (metadataTimer !== null) clearTimeout(metadataTimer);
        reconciler.dispose();
        unregisterGlobalCanceller();
    }

    assert.equal(events.listenerCount(eventTypes.GENERATION_ENDED), 0);
    assert.equal(events.listenerCount(eventTypes.GENERATION_STOPPED), 0);
    assert.equal(events.listenerCount(eventTypes.GROUP_WRAPPER_FINISHED), 0);
    assert.equal(fake.listenerCount(AGENT_RUN_STATE_CHANGED_EVENT), 0);
});

test('sync:applied marks chat revision superseded immediately when idle and just before deferred reload', async () => {
    const fake = createFakeWindow();
    const events = createFakeEventSource();
    let generationActive = false;
    const timeline = [];
    const settings = Promise.withResolvers();
    const dispatch = createSyncAppliedDispatcher({ invalidateInvokeAll() {}, targetWindow: fake.window });
    const reconciler = installSyncAppliedReconciler({
        cancelPendingSettingsSave() {},
        cancelDebouncedChatSave() {},
        reloadCurrentChat: async () => { timeline.push('reload'); },
        getSettings: () => settings.promise,
        getCharacters: async () => {},
        isGenerationActive: () => generationActive,
        eventSource: events,
        eventTypes: { GENERATION_ENDED: 'ended', GENERATION_STOPPED: 'stopped' },
        targetWindow: fake.window,
        markActiveChatRevisionSupersededBySync: () => { timeline.push('mark'); },
    });

    try {
        dispatch({ reason: 'pull', scopes: ['chats', 'settings'], appliedAtMs: 1 });
        assert.deepEqual(timeline, ['mark']);
        settings.resolve();
        await flushMicrotasks();
        assert.deepEqual(timeline.slice(-2), ['mark', 'reload']);

        timeline.length = 0;
        generationActive = true;
        dispatch({ reason: 'pull', scopes: ['chats'], appliedAtMs: 2 });
        await flushMicrotasks();
        assert.equal(reconciler.isPendingChatReload(), true);
        assert.deepEqual(timeline, []);
        generationActive = false;
        events.emit('ended');
        await flushMicrotasks();
        assert.deepEqual(timeline, ['mark', 'reload']);
    } finally {
        reconciler.dispose();
    }
});

test('page reload pending cancels affected saves and skips active-state reload IPC', async () => {
    const fake = createFakeWindow();
    const events = createFakeEventSource();
    const state = createSyncReloadState();
    const timeline = [];
    const dispatch = createSyncAppliedDispatcher({ invalidateInvokeAll() {}, targetWindow: fake.window });
    const reconciler = installSyncAppliedReconciler({
        cancelPendingSettingsSave() { timeline.push('settings'); },
        cancelPendingGlobalVariablesSaves() { timeline.push('globals'); },
        cancelPendingWorldInfoSettingsSave() { timeline.push('world'); },
        cancelDebouncedChatSave() { timeline.push('chat'); },
        cancelDebouncedMetadataSave() { timeline.push('metadata'); },
        getSettings: async () => { timeline.push('reload:settings'); },
        getCharacters: async () => { timeline.push('reload:characters'); },
        reloadCurrentChat: async () => { timeline.push('reload:chat'); },
        isGenerationActive: () => false,
        eventSource: events,
        eventTypes: { GENERATION_ENDED: 'ended', GENERATION_STOPPED: 'stopped' },
        targetWindow: fake.window,
        isPageReloadPending: state.isSyncReloadPending,
        markActiveChatRevisionSupersededBySync: () => { timeline.push('mark'); },
    });

    try {
        const expected = ['settings', 'globals', 'world', 'chat', 'metadata', 'mark'];
        const payload = { reason: 'pull', allDatasets: true, appliedAtMs: 3 };
        await state.withPendingSyncPullReload(async () => {
            dispatch(payload);
            assert.deepEqual(timeline, expected);
            return { result: { status: 'completed' } };
        });
        assert.equal(state.isSyncReloadCommitted(), true);
        dispatch(payload);
        await flushMicrotasks();
        assert.deepEqual(timeline, [...expected, ...expected]);
    } finally {
        reconciler.dispose();
    }
});

test('overlapping pulls release only their own pending state and partial mutation commits reload', async () => {
    const state = createSyncReloadState();
    const gate = Promise.withResolvers();
    const first = state.withPendingSyncPullReload(() => gate.promise);
    assert.equal(state.isSyncReloadPending(), true);
    await assert.rejects(state.withPendingSyncPullReload(async () => { throw new Error('offline'); }), /offline/);
    assert.equal(state.isSyncReloadPending(), true);
    gate.resolve({ result: { status: 'failed', failure_kind: 'without_local_mutation' } });
    await first;
    assert.equal(state.isSyncReloadPending(), false);
    await state.withPendingSyncPullReload(async () => ({
        result: { status: 'failed', failure_kind: 'after_partial_local_mutation' },
    }));
    assert.equal(state.isSyncReloadCommitted(), true);
    assert.equal(state.isSyncReloadPending(), true);
});

test('remote terminal reports without summary commit reload state', async () => {
    resetSyncReloadStateForTests();
    setRemoteSyncReloadPending(true);
    const { showSyncReportResult, showLanSyncCompleted } = await loadSyncListeners();
    const previousWindow = globalThis.window;
    globalThis.window = {
        addEventListener() {},
        removeEventListener() {},
        location: { reload() {} },
    };

    try {
        await showSyncReportResult({
            job: {
                origin: { type: 'remote_request' },
                endpoint: { type: 'remote_server' },
            },
            result: { status: 'completed' },
        }, {
            showLanCompleted: payload => showLanSyncCompleted(payload, {
                loadPopup: async () => ({
                    callGenericPopup: async () => {},
                    POPUP_TYPE: { TEXT: 'text' },
                }),
            }),
        });

        assert.equal(isSyncReloadPending(), true);
    } finally {
        resetSyncReloadStateForTests();
        if (previousWindow === undefined) {
            delete globalThis.window;
        } else {
            globalThis.window = previousWindow;
        }
    }
});

test('sync completion always prepares reload when UI work throws', async () => {
    const { showSyncReportResult, showLanSyncCompleted, showTtSyncCompleted } = await loadSyncListeners();
    const previousWindow = globalThis.window;
    const reloads = [];
    const preparer = registerSyncReloadPreparer(() => reloads.push('prepare'));
    globalThis.window = {
        addEventListener() {},
        removeEventListener() {},
        dispatchEvent() {},
        location: { reload() { reloads.push('reload'); } },
    };

    try {
        const throwingLan = payload => showLanSyncCompleted(payload, {
            closeProgress: async () => { throw new Error('lan popup failed'); },
        });
        await assert.rejects(showSyncReportResult({
            job: { endpoint: { type: 'lan_peer' } },
            result: { status: 'completed', summary: { files_total: 1, bytes_total: 2 } },
        }, { showLanCompleted: throwingLan }), /lan popup failed/);
        assert.deepEqual(reloads, ['prepare', 'reload']);

        resetSyncReloadStateForTests();
        reloads.length = 0;
        registerSyncReloadPreparer(() => reloads.push('prepare'));
        const throwingTt = payload => showTtSyncCompleted(payload, {
            closeProgress: async () => { throw new Error('tt popup failed'); },
        });
        await assert.rejects(showSyncReportResult({
            job: { endpoint: { type: 'remote_server' }, intent: 'replicate_remote_to_local' },
            result: { status: 'completed', summary: { files_total: 1, bytes_total: 2 } },
        }, { showTtCompleted: throwingTt }), /tt popup failed/);
        assert.deepEqual(reloads, ['prepare', 'reload']);

        resetSyncReloadStateForTests();
        reloads.length = 0;
        registerSyncReloadPreparer(() => reloads.push('prepare'));
        await assert.rejects(showSyncReportResult({
            job: { endpoint: { type: 'lan_peer' } },
            result: { status: 'failed', failure_kind: 'after_partial_local_mutation' },
        }, {
            loadErrorPopup: async () => { throw new Error('error popup import failed'); },
        }), /error popup import failed/);
        assert.deepEqual(reloads, ['prepare', 'reload']);
    } finally {
        preparer();
        resetSyncReloadStateForTests();
        if (previousWindow === undefined) {
            delete globalThis.window;
        } else {
            globalThis.window = previousWindow;
        }
    }
});

test('completed reports without summary reload for remote requests and TT pulls', async () => {
    const { showSyncReportResult, showLanSyncCompleted, showTtSyncCompleted } = await loadSyncListeners();
    const previousWindow = globalThis.window;
    globalThis.window = {
        addEventListener() {},
        removeEventListener() {},
        dispatchEvent() {},
        location: { reload() {} },
    };

    const popup = async () => ({
        callGenericPopup: async () => {},
        POPUP_TYPE: { TEXT: 'text' },
    });
    try {
        const reloads = [];
        const lanCompleted = payload => showLanSyncCompleted(payload, {
            loadPopup: popup,
            prepareReload: () => reloads.push('lan'),
        });
        await showSyncReportResult({
            job: {
                origin: { type: 'remote_request' },
                endpoint: { type: 'remote_server' },
            },
            result: { status: 'completed' },
        }, { showLanCompleted: lanCompleted });
        assert.deepEqual(reloads, ['lan']);
        assert.equal(isSyncReloadPending(), true);

        resetSyncReloadStateForTests();
        const ttCompleted = payload => showTtSyncCompleted(payload, {
            loadPopup: popup,
            prepareReload: () => reloads.push('tt'),
        });
        await showSyncReportResult({
            job: { endpoint: { type: 'remote_server' }, intent: 'replicate_remote_to_local' },
            result: { status: 'completed' },
        }, { showTtCompleted: ttCompleted });
        assert.deepEqual(reloads, ['lan', 'tt']);
        assert.equal(isSyncReloadPending(), true);
    } finally {
        resetSyncReloadStateForTests();
        if (previousWindow === undefined) {
            delete globalThis.window;
        } else {
            globalThis.window = previousWindow;
        }
    }
});

test('reconciler isolates per-stage reload errors and ignores stale in-flight global-variable flush after reset', async () => {
    const fake = createFakeWindow();
    const events = createFakeEventSource();
    const errors = [];
    let charactersReloads = 0;
    let chatReloads = 0;

    // Verify in-flight global-variable patch response is ignored once reset() runs on sync:applied.
    const liveGlobals = { score: 1 };
    const inFlightGate = Promise.withResolvers();
    const persister = createDebouncedGlobalVariablesPersister({
        getVariables: () => liveGlobals,
        delayMs: 100,
        invokeTransport: async () => {
            await inFlightGate.promise;
            return { variables: { score: 1 } };
        },
    });
    const unregisterGlobalCanceller = registerGlobalVariablesCanceller(() => persister.reset());

    const dispatch = createSyncAppliedDispatcher({
        invalidateInvokeAll() {},
        targetWindow: fake.window,
    });

    const reconciler = installSyncAppliedReconciler({
        cancelPendingSettingsSave() {},
        cancelPendingGlobalVariablesSaves,
        cancelDebouncedChatSave() {},
        async getSettings() {
            // Simulate synced settings updating globals, then throwing on a follow-up UI step.
            liveGlobals.score = 999;
            throw new Error('settings reload boom');
        },
        async getCharacters() {
            charactersReloads += 1;
        },
        async reloadCurrentChat() {
            chatReloads += 1;
        },
        isGenerationActive: () => false,
        eventSource: events,
        eventTypes: {
            GENERATION_ENDED: 'generation_ended',
            GENERATION_STOPPED: 'generation_stopped',
        },
        targetWindow: fake.window,
        onError(error, stage) {
            errors.push({ message: String(error), stage });
        },
    });

    try {
        persister.recordSet('score', 1);
        const staleFlushPromise = persister.flush();
        await Promise.resolve();

        // Sync arrives while stale flush is in flight; unknown scope triggers fail-safe full reload.
        assert.deepEqual(
            classifySyncAppliedScopes({ allDatasets: false, scopes: ['future_unknown'] }),
            { reloadSettings: true, reloadCharacters: true, reloadChats: true },
        );

        dispatch({
            reason: 'tt_sync_pull',
            datasetIds: ['future.dataset'],
            allDatasets: false,
            scopes: ['future_unknown'],
            appliedAtMs: 500,
        });
        await flushMicrotasks();

        // Stale in-flight flush settles AFTER sync: MUST NOT overwrite `liveGlobals.score = 999` with `1`!
        inFlightGate.resolve();
        await staleFlushPromise;
        assert.equal(liveGlobals.score, 999);

        // Settings failure must NOT prevent characters/chats reload or wedge later events!
        assert.equal(charactersReloads, 1);
        assert.equal(chatReloads, 1);
        assert.equal(errors.length, 1);
        assert.equal(errors[0].stage, 'settings');

        dispatch({
            reason: 'lan_sync',
            datasetIds: ['characters.cards'],
            allDatasets: false,
            scopes: ['characters'],
            appliedAtMs: 600,
        });
        await flushMicrotasks();
        assert.equal(charactersReloads, 2);
        assert.equal(chatReloads, 1);
    } finally {
        reconciler.dispose();
        unregisterGlobalCanceller();
    }
});

test('reconciler respects isGroupGenerating independently and serializes deferred chat reload against active settings reconcile', async () => {
    const fake = createFakeWindow();
    const events = createFakeEventSource();
    const eventTypes = {
        GENERATION_ENDED: 'generation_ended',
        GENERATION_STOPPED: 'generation_stopped',
        GROUP_WRAPPER_FINISHED: 'group_wrapper_finished',
    };

    let groupGenerating = true;
    const settingsGate = Promise.withResolvers();
    const order = [];

    const dispatch = createSyncAppliedDispatcher({
        invalidateInvokeAll() {},
        targetWindow: fake.window,
    });

    const reconciler = installSyncAppliedReconciler({
        cancelPendingSettingsSave() {},
        cancelDebouncedChatSave() {},
        async getSettings() {
            order.push('settings:start');
            await settingsGate.promise;
            order.push('settings:end');
        },
        async getCharacters() {},
        async reloadCurrentChat() {
            order.push('chat:reload');
        },
        // Intentionally false while `isGroupGenerating` alone is true.
        isGenerationActive: () => false,
        isGroupGenerating: () => groupGenerating,
        eventSource: events,
        eventTypes,
        targetWindow: fake.window,
    });

    try {
        // 1. Chats sync while ONLY `isGroupGenerating` is true must defer, and even GENERATION_STOPPED
        // must NOT trigger premature reload while group wrapper is still running.
        dispatch({
            reason: 'tt_sync_pull',
            datasetIds: ['chat.group.history'],
            allDatasets: false,
            scopes: ['chats'],
            appliedAtMs: 100,
        });
        await flushMicrotasks();
        assert.equal(reconciler.isPendingChatReload(), true);
        assert.deepEqual(order, []);

        events.emit(eventTypes.GENERATION_STOPPED);
        await flushMicrotasks();
        assert.equal(reconciler.isPendingChatReload(), true);
        assert.deepEqual(order, []);

        // 2. While a settings-only sync pass is awaiting `getSettings()`, group generation finishes:
        // deferred chat reload MUST wait for `getSettings()` to finish instead of overlapping!
        dispatch({
            reason: 'tt_sync_pull',
            datasetIds: ['settings.core'],
            allDatasets: false,
            scopes: ['settings'],
            appliedAtMs: 200,
        });
        assert.deepEqual(order, ['settings:start']);

        groupGenerating = false;
        events.emit(eventTypes.GROUP_WRAPPER_FINISHED);
        await flushMicrotasks();
        assert.deepEqual(order, ['settings:start']);

        settingsGate.resolve();
        await flushMicrotasks();
        assert.deepEqual(order, ['settings:start', 'settings:end', 'chat:reload']);
        assert.equal(reconciler.isPendingChatReload(), false);
    } finally {
        reconciler.dispose();
    }
});

test('P1-01: cancels affected debouncers immediately on sync:applied arrival even while an earlier reconcile pass is blocked (and on queued registration)', async () => {
    const fake = createFakeWindow();
    const events = createFakeEventSource();
    const eventTypes = {
        GENERATION_ENDED: 'generation_ended',
        GENERATION_STOPPED: 'generation_stopped',
    };

    const settingsGate = Promise.withResolvers();
    let chatTimer = null;
    let metadataTimer = null;
    let staleChatSaveFired = 0;
    let staleMetadataSaveFired = 0;
    let chatCancelCount = 0;
    let metadataCancelCount = 0;
    let settingsReloadCount = 0;
    let chatReloadCount = 0;
    const errors = [];

    const dispatch = createSyncAppliedDispatcher({
        invalidateInvokeAll() {},
        targetWindow: fake.window,
    });

    const reconciler = installSyncAppliedReconciler({
        cancelPendingSettingsSave() {},
        cancelDebouncedChatSave() {
            chatCancelCount += 1;
            if (chatTimer !== null) {
                clearTimeout(chatTimer);
                chatTimer = null;
            }
        },
        cancelDebouncedMetadataSave() {
            metadataCancelCount += 1;
            if (metadataTimer !== null) {
                clearTimeout(metadataTimer);
                metadataTimer = null;
            }
        },
        async getSettings() {
            settingsReloadCount += 1;
            await settingsGate.promise;
        },
        async getCharacters() {},
        async reloadCurrentChat() {
            chatReloadCount += 1;
        },
        isGenerationActive: () => false,
        eventSource: events,
        eventTypes,
        targetWindow: fake.window,
        onError(error, stage) {
            errors.push({ error, stage });
        },
    });

    try {
        // 1. Start a settings reconcile pass and block it inside `getSettings()`.
        dispatch({
            reason: 'tt_sync_pull',
            datasetIds: ['settings.core'],
            allDatasets: false,
            scopes: ['settings'],
            appliedAtMs: 100,
        });
        assert.equal(settingsReloadCount, 1);
        assert.equal(chatCancelCount, 0);

        // 2. Arm short 15ms debounced chat & metadata timers while `getSettings()` is still blocked.
        chatTimer = setTimeout(() => { staleChatSaveFired += 1; }, 15);
        metadataTimer = setTimeout(() => { staleMetadataSaveFired += 1; }, 15);

        // 3. Dispatch a second `chats` sync:applied while `getSettings()` is STILL blocked.
        dispatch({
            reason: 'tt_sync_pull',
            datasetIds: ['chat.character.history'],
            allDatasets: false,
            scopes: ['chats'],
            appliedAtMs: 200,
        });

        // Cancellations MUST have run synchronously BEFORE `getSettings()` resolves!
        assert.equal(chatCancelCount, 1, 'cancelDebouncedChatSave must run immediately on arrival');
        assert.equal(metadataCancelCount, 1, 'cancelDebouncedMetadataSave must run immediately on arrival');
        assert.equal(chatReloadCount, 0, 'chat reload must wait behind in-flight getSettings()');

        // Wait 40ms while `getSettings()` is STILL blocked -> stale timers must NEVER fire!
        await new Promise((resolve) => setTimeout(resolve, 40));
        assert.equal(staleChatSaveFired, 0, 'cancelled debounced chat timer must NEVER fire while getSettings() is blocked');
        assert.equal(staleMetadataSaveFired, 0, 'cancelled debounced metadata timer must NEVER fire while getSettings() is blocked');

        // Resolve `getSettings()` -> follow-up chat reload executes cleanly afterwards.
        settingsGate.resolve();
        await flushMicrotasks();
        assert.equal(chatReloadCount, 1);
        assert.deepEqual(errors, []);
    } finally {
        if (chatTimer !== null) clearTimeout(chatTimer);
        if (metadataTimer !== null) clearTimeout(metadataTimer);
        reconciler.dispose();
    }

    // 4. Also verify pre-ready queued payloads trigger `onEventReceived` synchronously for ALL queued items
    // upon consumer registration, and an error in `onEventReceived` never blocks queueing/processing.
    const queuedFake = createFakeWindow();
    const queuedDispatch = createSyncAppliedDispatcher({
        invalidateInvokeAll() {},
        targetWindow: queuedFake.window,
    });
    queuedDispatch({
        reason: 'tt_sync_pull',
        datasetIds: ['settings.core'],
        allDatasets: false,
        scopes: ['settings'],
        appliedAtMs: 10,
    });
    queuedDispatch({
        reason: 'tt_sync_pull',
        datasetIds: ['chat.character.history'],
        allDatasets: false,
        scopes: ['chats'],
        appliedAtMs: 20,
    });

    const receivedScopes = [];
    const handledScopes = [];
    const hookErrors = [];
    const firstGate = Promise.withResolvers();
    const unsubscribe = registerSyncAppliedConsumer(
        async (payload) => {
            handledScopes.push(payload.scopes);
            if (handledScopes.length === 1) {
                await firstGate.promise;
            }
        },
        queuedFake.window,
        {
            onEventReceived(payload) {
                receivedScopes.push(payload.scopes);
                if (payload.scopes.includes('settings')) {
                    throw new Error('simulated onEventReceived hook failure');
                }
            },
            onError(error) {
                hookErrors.push(String(error));
            },
        },
    );

    try {
        // Both pre-ready queued payloads must have run `onEventReceived` synchronously BEFORE pass #1 finishes!
        assert.deepEqual(receivedScopes, [['settings'], ['chats']]);
        assert.equal(hookErrors.length, 1);
        assert.match(hookErrors[0], /simulated onEventReceived hook failure/);
        assert.deepEqual(handledScopes, [['settings']]);

        firstGate.resolve();
        await flushMicrotasks();
        assert.deepEqual(handledScopes, [['settings'], ['chats']]);
    } finally {
        unsubscribe();
    }
});

test('P1-02: Agent Run async cancel stays deferred across GENERATION_STOPPED and shares bidirectional serialization with live sync passes', async () => {
    const fake = createFakeWindow();
    const events = createFakeEventSource();
    const eventTypes = {
        GENERATION_ENDED: 'generation_ended',
        GENERATION_STOPPED: 'generation_stopped',
    };

    let activeAgentRun = true;
    const chatReloadGate = Promise.withResolvers();
    const order = [];
    let activeReloads = 0;
    let maxConcurrentReloads = 0;
    let settingsCancelCount = 0;
    let settingsTimer = null;
    let staleSettingsSaveFired = 0;
    let chatReloadCount = 0;
    let settingsReloadCount = 0;

    const dispatch = createSyncAppliedDispatcher({
        invalidateInvokeAll() {},
        targetWindow: fake.window,
    });

    const reconciler = installSyncAppliedReconciler({
        cancelPendingSettingsSave() {
            settingsCancelCount += 1;
            if (settingsTimer !== null) {
                clearTimeout(settingsTimer);
                settingsTimer = null;
            }
        },
        cancelDebouncedChatSave() {},
        async getSettings() {
            activeReloads += 1;
            maxConcurrentReloads = Math.max(maxConcurrentReloads, activeReloads);
            settingsReloadCount += 1;
            order.push('settings:start');
            await Promise.resolve();
            order.push('settings:end');
            activeReloads -= 1;
        },
        async getCharacters() {},
        async reloadCurrentChat() {
            activeReloads += 1;
            maxConcurrentReloads = Math.max(maxConcurrentReloads, activeReloads);
            chatReloadCount += 1;
            order.push('chat:start');
            await chatReloadGate.promise;
            order.push('chat:end');
            activeReloads -= 1;
        },
        isGenerationActive: () => activeAgentRun,
        eventSource: events,
        eventTypes,
        targetWindow: fake.window,
    });

    try {
        assert.equal(AGENT_RUN_STATE_CHANGED_EVENT, 'tauritavern-agent-run-state-changed');
        assert.equal(fake.listenerCount(AGENT_RUN_STATE_CHANGED_EVENT), 1);

        // 1. Chats sync arrives while Agent Run is active -> deferred.
        dispatch({
            reason: 'tt_sync_pull',
            datasetIds: ['chat.character.history'],
            allDatasets: false,
            scopes: ['chats'],
            appliedAtMs: 100,
        });
        await flushMicrotasks();
        assert.equal(chatReloadCount, 0);
        assert.equal(reconciler.isPendingChatReload(), true);

        // 2. GENERATION_STOPPED fires while Agent Run cancel IPC is STILL in flight (`activeAgentRun === true`).
        events.emit(eventTypes.GENERATION_STOPPED);
        await flushMicrotasks();
        assert.equal(chatReloadCount, 0, 'must NOT reload while Agent Run is still active');
        assert.equal(reconciler.isPendingChatReload(), true);

        // 3. Agent Run finishes (`activeRun = null`, `isGenerationActive()` becomes `false`) and dispatches
        // AGENT_RUN_STATE_CHANGED_EVENT on targetWindow -> deferred reload starts ONCE and blocks on IPC.
        activeAgentRun = false;
        fake.window.dispatchEvent(new fake.window.CustomEvent(AGENT_RUN_STATE_CHANGED_EVENT, {
            detail: { activeRun: null },
        }));
        await flushMicrotasks();
        assert.equal(chatReloadCount, 1);
        assert.equal(reconciler.isPendingChatReload(), false);
        assert.deepEqual(order, ['chat:start']);

        // 4. While deferred `reloadCurrentChat()` is blocked awaiting IPC, dispatch a `settings` sync:applied:
        //    - P1-01: `cancelPendingSettingsSave()` MUST run synchronously on arrival!
        //    - P1-02: `getSettings()` MUST wait until the in-flight deferred `reloadCurrentChat()` finishes!
        settingsTimer = setTimeout(() => { staleSettingsSaveFired += 1; }, 15);
        dispatch({
            reason: 'tt_sync_pull',
            datasetIds: ['settings.core'],
            allDatasets: false,
            scopes: ['settings'],
            appliedAtMs: 200,
        });
        assert.equal(settingsCancelCount, 1, 'cancelPendingSettingsSave must run synchronously while deferred chat reload is in flight');
        assert.equal(settingsReloadCount, 0, 'getSettings() must NOT overlap in-flight deferred reloadCurrentChat()');

        await new Promise((resolve) => setTimeout(resolve, 35));
        assert.equal(staleSettingsSaveFired, 0, 'cancelled settings debounce must NEVER fire while waiting on deferred chat reload');
        assert.equal(settingsReloadCount, 0, 'getSettings() must still wait until deferred reloadCurrentChat() settles');

        // 5. Resolve deferred `reloadCurrentChat()` -> `getSettings()` runs strictly after, with zero overlap.
        chatReloadGate.resolve();
        await flushMicrotasks();
        assert.equal(settingsReloadCount, 1);
        assert.equal(maxConcurrentReloads, 1);
        assert.deepEqual(order, ['chat:start', 'chat:end', 'settings:start', 'settings:end']);
    } finally {
        if (settingsTimer !== null) clearTimeout(settingsTimer);
        reconciler.dispose();
    }

    assert.equal(fake.listenerCount(AGENT_RUN_STATE_CHANGED_EVENT), 0);
});

test('P1-02: stopGeneration early hideStopButton settles cleanly once unblockGeneration calls notifyGenerationStateChanged (and dispose suppresses queued deferred reloads)', async () => {
    const fake = createFakeWindow();
    const events = createFakeEventSource();
    const eventTypes = {
        GENERATION_ENDED: 'generation_ended',
        GENERATION_STOPPED: 'generation_stopped',
    };

    let generationActive = true;
    let chatReloadCount = 0;

    const dispatch = createSyncAppliedDispatcher({
        invalidateInvokeAll() {},
        targetWindow: fake.window,
    });

    const reconciler = installSyncAppliedReconciler({
        cancelPendingSettingsSave() {},
        cancelDebouncedChatSave() {},
        async getSettings() {},
        async getCharacters() {},
        async reloadCurrentChat() {
            chatReloadCount += 1;
        },
        isGenerationActive: () => generationActive,
        eventSource: events,
        eventTypes,
        targetWindow: fake.window,
    });

    try {
        dispatch({
            reason: 'lan_sync',
            datasetIds: ['chat.character.history'],
            allDatasets: false,
            scopes: ['chats'],
            appliedAtMs: 100,
        });
        await flushMicrotasks();
        assert.equal(chatReloadCount, 0);
        assert.equal(reconciler.isPendingChatReload(), true);

        // Simulate stopGeneration(): hideStopButton() emits GENERATION_ENDED and stopGeneration() emits
        // GENERATION_STOPPED while `is_send_press` (`generationActive`) is still `true`.
        events.emit(eventTypes.GENERATION_ENDED);
        events.emit(eventTypes.GENERATION_STOPPED);
        await flushMicrotasks();
        assert.equal(chatReloadCount, 0);
        assert.equal(reconciler.isPendingChatReload(), true);

        // Later, unblockGeneration() flips `is_send_press` to `false` without re-emitting GENERATION_ENDED
        // and calls `notifyGenerationStateChanged()` -> deferred reload executes ONCE!
        generationActive = false;
        reconciler.notifyGenerationStateChanged();
        await flushMicrotasks();
        assert.equal(chatReloadCount, 1);
        assert.equal(reconciler.isPendingChatReload(), false);

        // Extra notifications after reload settled are clean no-ops.
        reconciler.notifyGenerationStateChanged();
        await flushMicrotasks();
        assert.equal(chatReloadCount, 1);

        // Verify dispose() prevents a queued deferred reload from calling reloadCurrentChat().
        generationActive = true;
        dispatch({
            reason: 'lan_sync',
            datasetIds: ['chat.character.history'],
            allDatasets: false,
            scopes: ['chats'],
            appliedAtMs: 200,
        });
        await flushMicrotasks();
        assert.equal(reconciler.isPendingChatReload(), true);

        generationActive = false;
        reconciler.notifyGenerationStateChanged();
        reconciler.dispose();
        await flushMicrotasks();
        assert.equal(chatReloadCount, 1, 'dispose() must prevent queued deferred reload from running');
    } finally {
        reconciler.dispose();
    }
});
