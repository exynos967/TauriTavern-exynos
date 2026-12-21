import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import path from 'node:path';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';
import ts from 'typescript';

import {
    SCOPED_SCRIPT_RUNTIME_GATE_STATE,
    attachForwardedTavernEvents,
    awaitScopedScriptRuntimeReconcile,
    createTavernHelperHostRuntimeController,
    getForwardedTavernEvents,
    isNativeScopedScriptRuntimeAllowed,
    isScopedScriptRuntimeDelegatedToThirdParty,
    registerScopedScriptRuntimeReconciler,
    resolveScopedScriptRuntimeGateState,
} from '../src/tauri/main/services/tavern-helper/host-runtime-gate.js';
import { mountTavernHelperSandbox } from '../src/tauri/main/services/tavern-helper/sandbox-host-controller.js';
import { createScopedScriptRuntime } from '../src/tauri/main/services/tavern-helper/scoped-script-runtime.js';

const SAMPLE_EVENT_TYPES = {
    APP_READY: 'app_ready',
    EXTENSIONS_FIRST_LOAD: 'extensions_first_load',
    EXTENSION_SETTINGS_LOADED: 'extension_settings_loaded',
    SETTINGS_LOADED_AFTER: 'settings_loaded_after',
    SETTINGS_UPDATED: 'settings_updated',
    MESSAGE_RECEIVED: 'message_received',
    MESSAGE_SENT: 'message_sent',
    MESSAGE_EDITED: 'message_edited',
    MESSAGE_DELETED: 'message_deleted',
    MESSAGE_SWIPED: 'message_swiped',
    MESSAGE_UPDATED: 'message_updated',
    CHAT_CHANGED: 'chat_id_changed',
    GENERATION_STARTED: 'generation_started',
    GENERATION_AFTER_COMMANDS: 'GENERATION_AFTER_COMMANDS',
    GENERATION_STOPPED: 'generation_stopped',
    GENERATION_ENDED: 'generation_ended',
    CHARACTER_EDITED: 'character_edited',
    CHARACTER_DELETED: 'characterDeleted',
    OAI_PRESET_CHANGED_AFTER: 'oai_preset_changed_after',
    WORLDINFO_UPDATED: 'worldinfo_updated',
    WORLDINFO_SETTINGS_UPDATED: 'worldinfo_settings_updated',
};

function createMockEventSource() {
    /** @type {Map<string, Set<(...args: unknown[]) => void>>} */
    const listeners = new Map();
    return {
        listeners,
        on(evt, fn) {
            if (!listeners.has(evt)) listeners.set(evt, new Set());
            listeners.get(evt).add(fn);
        },
        once(evt, fn) {
            const wrapper = (...args) => {
                this.removeListener(evt, wrapper);
                fn(...args);
            };
            this.on(evt, wrapper);
        },
        removeListener(evt, fn) {
            listeners.get(evt)?.delete(fn);
        },
        emit(evt, ...args) {
            for (const fn of Array.from(listeners.get(evt) || [])) {
                fn(...args);
            }
        },
        listenerCount(evt) {
            return listeners.get(evt)?.size ?? 0;
        },
    };
}

test('A-09: resolveScopedScriptRuntimeGateState enforces strict three-state fail-closed semantics', async () => {
    const errors = [];

    // 1. Confirmed JS-Slash-Runner enabled -> 'delegated'
    const delegatedState = await resolveScopedScriptRuntimeGateState({
        loadExtensions: async () => ({
            isOfflineExtensionsDiscoveryReady: () => true,
            extensionNames: ['code-render', 'third-party/JS-Slash-Runner'],
            extension_settings: { disabledExtensions: [] },
            findExtension: (name) => (name === 'JS-Slash-Runner'
                ? { name: 'third-party/JS-Slash-Runner', enabled: true }
                : null),
        }),
    });
    assert.equal(delegatedState, SCOPED_SCRIPT_RUNTIME_GATE_STATE.DELEGATED);
    assert.equal(isNativeScopedScriptRuntimeAllowed(delegatedState), false);
    assert.equal(
        await isScopedScriptRuntimeDelegatedToThirdParty({
            loadExtensions: async () => ({
                findExtension: (name) => (name === 'JS-Slash-Runner'
                    ? { name: 'third-party/JS-Slash-Runner', enabled: true }
                    : null),
            }),
        }),
        true,
    );

    // 2. Confirmed discovery ready + valid settings + JS-Slash-Runner disabled -> 'native'
    const disabledRunnerState = await resolveScopedScriptRuntimeGateState({
        loadExtensions: async () => ({
            isOfflineExtensionsDiscoveryReady: () => true,
            extensionNames: ['code-render', 'third-party/JS-Slash-Runner'],
            extension_settings: { disabledExtensions: ['third-party/JS-Slash-Runner'] },
            findExtension: () => ({ name: 'third-party/JS-Slash-Runner', enabled: false }),
        }),
    });
    assert.equal(disabledRunnerState, SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE);
    assert.equal(isNativeScopedScriptRuntimeAllowed(disabledRunnerState), true);

    // 3. Confirmed discovery ready (even with empty extensionNames) + JS-Slash-Runner absent -> 'native'
    const emptyReadyState = await resolveScopedScriptRuntimeGateState({
        loadExtensions: async () => ({
            isOfflineExtensionsDiscoveryReady: () => true,
            extensionNames: [],
            extension_settings: { disabledExtensions: [] },
            findExtension: () => null,
        }),
    });
    assert.equal(emptyReadyState, SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE);

    // 4. Compatible module without isOfflineExtensionsDiscoveryReady: requires non-empty extensionNames + disabledExtensions
    const compatReadyState = await resolveScopedScriptRuntimeGateState({
        loadExtensions: async () => ({
            extensionNames: ['code-render'],
            extension_settings: { disabledExtensions: [] },
            findExtension: () => null,
        }),
    });
    assert.equal(compatReadyState, SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE);

    // 5. Discovery NOT yet ready -> MUST return 'unknown' (fail-closed!)
    assert.equal(
        await resolveScopedScriptRuntimeGateState({
            loadExtensions: async () => ({
                isOfflineExtensionsDiscoveryReady: () => false,
                extensionNames: ['code-render'],
                extension_settings: { disabledExtensions: [] },
                findExtension: () => null,
            }),
        }),
        SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN,
    );

    // 6. Empty manifest without discovery-ready signal -> MUST return 'unknown' (fail-closed!)
    assert.equal(
        await resolveScopedScriptRuntimeGateState({
            loadExtensions: async () => ({
                extensionNames: [],
                extension_settings: { disabledExtensions: [] },
                findExtension: () => null,
            }),
        }),
        SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN,
    );

    // 7. Missing extension_settings.disabledExtensions -> MUST return 'unknown'
    assert.equal(
        await resolveScopedScriptRuntimeGateState({
            loadExtensions: async () => ({
                isOfflineExtensionsDiscoveryReady: () => true,
                extensionNames: ['code-render'],
                extension_settings: {},
                findExtension: () => null,
            }),
        }),
        SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN,
    );

    // 8. Missing findExtension or bare mock -> MUST return 'unknown'
    assert.equal(
        await resolveScopedScriptRuntimeGateState({
            loadExtensions: async () => ({
                isOfflineExtensionsDiscoveryReady: () => true,
                extensionNames: ['code-render'],
                extension_settings: { disabledExtensions: [] },
            }),
        }),
        SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN,
    );
    assert.equal(
        await resolveScopedScriptRuntimeGateState({
            loadExtensions: async () => ({
                findExtension: () => null,
            }),
        }),
        SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN,
    );

    // 9. Malformed findExtension return value or thrown error -> MUST return 'unknown'
    assert.equal(
        await resolveScopedScriptRuntimeGateState({
            loadExtensions: async () => ({
                isOfflineExtensionsDiscoveryReady: () => true,
                extensionNames: ['code-render'],
                extension_settings: { disabledExtensions: [] },
                findExtension: () => /** @type {any} */ ({ name: 'JS-Slash-Runner', enabled: 'yes' }),
            }),
        }),
        SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN,
    );
    assert.equal(
        await resolveScopedScriptRuntimeGateState({
            loadExtensions: async () => {
                throw new Error('dynamic import failed');
            },
            onError: (err) => errors.push(err),
        }),
        SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN,
    );
    assert.equal(errors.length, 1);
    assert.equal(isNativeScopedScriptRuntimeAllowed(SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN), false);
});

test('A-09: controller stays fail-closed on unknown, bounds retries, mounts once confirmed native, and tears down immediately when JS-Slash-Runner activates', async () => {
    const eventSource = createMockEventSource();
    /** @type {Array<{ id: number; fn: () => void; cancelled: boolean }>} */
    const scheduledTimers = [];
    let nextTimerId = 1;
    let currentGateState = SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN;
    let resolveCalls = 0;
    let mountCount = 0;
    let disposeCount = 0;
    const forwardedEmits = [];
    let actionBarMounted = false;

    const controller = createTavernHelperHostRuntimeController({
        eventSource,
        eventTypes: SAMPLE_EVENT_TYPES,
        resolveGateState: async () => {
            resolveCalls += 1;
            return currentGateState;
        },
        maxUnknownRetries: 2,
        retryDelayMs: 50,
        scheduleTimer: (fn) => {
            const entry = { id: nextTimerId++, fn, cancelled: false };
            scheduledTimers.push(entry);
            return entry;
        },
        cancelTimer: (handle) => {
            if (handle && typeof handle === 'object') /** @type {{ cancelled: boolean }} */ (handle).cancelled = true;
        },
        mountNativeRuntime: () => {
            mountCount += 1;
            actionBarMounted = true;
            const detachEvents = attachForwardedTavernEvents({
                eventSource,
                eventTypes: SAMPLE_EVENT_TYPES,
                emitEvent: (evt, ...args) => forwardedEmits.push({ evt, args }),
            });
            return {
                dispose() {
                    disposeCount += 1;
                    actionBarMounted = false;
                    detachEvents();
                },
            };
        },
    });

    controller.install();
    assert.equal(mountCount, 0, 'must not mount before APP_READY');

    // 1. APP_READY while gate is 'unknown' -> fail-closed (NO mount), schedules retry #1
    eventSource.emit(SAMPLE_EVENT_TYPES.APP_READY);
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(controller.getState(), SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN);
    assert.equal(controller.isMounted(), false);
    assert.equal(mountCount, 0);
    assert.equal(scheduledTimers.length, 1);

    // 2. Retry #1 and Retry #2 still 'unknown' -> hits maxUnknownRetries=2 and stops scheduling further timers
    scheduledTimers[0].fn();
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(scheduledTimers.length, 2);
    assert.equal(mountCount, 0);

    scheduledTimers[1].fn();
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(scheduledTimers.length, 2, 'must stop automatic retries once maxUnknownRetries is exhausted');
    assert.equal(controller.getUnknownRetryCount(), 2);
    assert.equal(mountCount, 0);
    assert.equal(resolveCalls, 3);

    // 3. Later SETTINGS_LOADED_AFTER fires once extensions manifest is ready and JS-Slash-Runner is absent -> mounts native runtime!
    currentGateState = SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE;
    eventSource.emit(SAMPLE_EVENT_TYPES.SETTINGS_LOADED_AFTER);
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(controller.getState(), SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE);
    assert.equal(controller.isMounted(), true);
    assert.equal(mountCount, 1);
    assert.equal(actionBarMounted, true);

    // Forwarded ST events are active while native runtime is mounted
    eventSource.emit(SAMPLE_EVENT_TYPES.MESSAGE_RECEIVED, 7);
    assert.deepEqual(forwardedEmits, [{ evt: SAMPLE_EVENT_TYPES.MESSAGE_RECEIVED, args: [7] }]);

    // 4. Subsequent SETTINGS_UPDATED while still 'native' is idempotent (no double mount)
    eventSource.emit(SAMPLE_EVENT_TYPES.SETTINGS_UPDATED);
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(mountCount, 1);
    assert.equal(disposeCount, 0);

    // 5. Third-party JS-Slash-Runner becomes enabled at runtime -> SETTINGS_UPDATED triggers immediate teardown!
    currentGateState = SCOPED_SCRIPT_RUNTIME_GATE_STATE.DELEGATED;
    eventSource.emit(SAMPLE_EVENT_TYPES.SETTINGS_UPDATED);
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(controller.getState(), SCOPED_SCRIPT_RUNTIME_GATE_STATE.DELEGATED);
    assert.equal(controller.isMounted(), false);
    assert.equal(disposeCount, 1);
    assert.equal(actionBarMounted, false);

    // Verify all 16 forwarded ST events were detached on teardown
    forwardedEmits.length = 0;
    eventSource.emit(SAMPLE_EVENT_TYPES.MESSAGE_RECEIVED, 8);
    assert.deepEqual(forwardedEmits, []);

    controller.dispose();
    assert.equal(eventSource.listenerCount(SAMPLE_EVENT_TYPES.SETTINGS_UPDATED), 0);
    assert.equal(eventSource.listenerCount(SAMPLE_EVENT_TYPES.SETTINGS_LOADED_AFTER), 0);
    assert.equal(eventSource.listenerCount(SAMPLE_EVENT_TYPES.EXTENSION_SETTINGS_LOADED), 0);
});

test('A-09: controller re-entrancy guard prevents stale native mount on concurrent delegation and blocks late mount after dispose', async () => {
    // Part 1: Re-entrant event arrives while first check is pending -> stale 'native' result MUST NOT mount before fresh 'delegated' check runs!
    {
        const eventSource = createMockEventSource();
        /** @type {Array<(state: 'native' | 'delegated' | 'unknown') => void>} */
        const resolvers = [];
        let mountCount = 0;

        const controller = createTavernHelperHostRuntimeController({
            eventSource,
            eventTypes: SAMPLE_EVENT_TYPES,
            resolveGateState: () => new Promise((resolve) => { resolvers.push(resolve); }),
            mountNativeRuntime: () => {
                mountCount += 1;
                return { dispose() {} };
            },
        });

        controller.install();
        eventSource.emit(SAMPLE_EVENT_TYPES.APP_READY);
        assert.equal(resolvers.length, 1);

        // Concurrent EXTENSION_SETTINGS_LOADED arrives while pass #1 is still awaiting
        eventSource.emit(SAMPLE_EVENT_TYPES.EXTENSION_SETTINGS_LOADED);
        assert.equal(resolvers.length, 1, 're-entrant trigger must coalesce rather than overlapping resolveGateState');

        // Pass #1 finishes with stale 'native' -> because pass #2 is queued, MUST re-evaluate before mounting!
        resolvers[0](SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE);
        await new Promise((r) => setTimeout(r, 10));
        assert.equal(mountCount, 0, 'must NOT mount stale native state while queued re-evaluation is pending');
        assert.equal(resolvers.length, 2);

        // Pass #2 confirms third-party JS-Slash-Runner is enabled -> remains unmounted!
        resolvers[1](SCOPED_SCRIPT_RUNTIME_GATE_STATE.DELEGATED);
        await new Promise((r) => setTimeout(r, 10));
        assert.equal(mountCount, 0);
        assert.equal(controller.getState(), SCOPED_SCRIPT_RUNTIME_GATE_STATE.DELEGATED);
        assert.equal(controller.isMounted(), false);
        controller.dispose();
    }

    // Part 2: dispose() while gate check is in-flight prevents late mount after resolve
    {
        const eventSource = createMockEventSource();
        /** @type {(state: 'native' | 'delegated' | 'unknown') => void} */
        let releaseGate = () => {};
        let mountCount = 0;

        const controller = createTavernHelperHostRuntimeController({
            eventSource,
            eventTypes: SAMPLE_EVENT_TYPES,
            resolveGateState: () => new Promise((resolve) => { releaseGate = resolve; }),
            mountNativeRuntime: () => {
                mountCount += 1;
                return { dispose() {} };
            },
        });

        controller.install();
        eventSource.emit(SAMPLE_EVENT_TYPES.APP_READY);
        controller.dispose();
        releaseGate(SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE);
        await new Promise((r) => setTimeout(r, 10));

        assert.equal(mountCount, 0, 'disposed controller must never mount native runtime when late gate resolves');
        assert.equal(controller.isMounted(), false);
    }
});

test('attachForwardedTavernEvents registers all 16 ST events, sanitizes payloads, and detaches cleanly', () => {
    const events = getForwardedTavernEvents(SAMPLE_EVENT_TYPES);
    assert.equal(events.length, 16);

    const eventSource = createMockEventSource();
    const emitted = [];
    const detach = attachForwardedTavernEvents({
        eventSource,
        eventTypes: SAMPLE_EVENT_TYPES,
        emitEvent: (evt, ...args) => emitted.push({ evt, args }),
    });

    assert.equal(eventSource.listeners.size, 16);
    for (const evt of events) {
        assert.equal(eventSource.listenerCount(evt), 1);
    }

    eventSource.emit(SAMPLE_EVENT_TYPES.MESSAGE_RECEIVED, 3, { ok: true, dropFn: () => {} });
    assert.deepEqual(emitted, [
        { evt: SAMPLE_EVENT_TYPES.MESSAGE_RECEIVED, args: [3, { ok: true }] },
    ]);

    detach();
    for (const evt of events) {
        assert.equal(eventSource.listenerCount(evt), 0);
    }
});


async function loadRealExtensionsWithHostGate({
    eventSource,
    getDiscoveredEntries,
    manifestByName,
    onScriptLoad,
}) {
    const noop = () => {};
    const jquery = {
        append() { return this; },
        css() { return this; },
        val() { return this; },
        prop() { return this; },
        on() { return this; },
        get: noop,
        toggleClass: noop,
    };
    const resourceUrl = (extension, file) => `/scripts/extensions/${extension}/${file}`;
    const dependencies = {
        '../lib.js': { getHljs: async () => ({}), Popper: { createPopper: noop } },
        '../script.js': {
            CLIENT_VERSION: 'SillyTavern:1.18.0:TauriTavern',
            eventSource: {
                emit: async (evt, ...args) => { eventSource.emit(evt, ...args); },
            },
            event_types: SAMPLE_EVENT_TYPES,
        },
        './templates.js': { renderTemplateAsync: async () => '' },
        './popup-menu.js': { initPopupMenu: noop },
        './utils.js': {
            delay: async () => {},
            equalsIgnoreCaseAndAccents: (left, right) => String(left).toLowerCase() === String(right).toLowerCase(),
            isSubsetOf: (superset, subset) => subset.every((x) => superset.includes(x)),
            versionCompare: () => true,
        },
        './i18n.js': { t: String.raw, getCurrentLocale: () => 'en', addLocaleData: noop },
        './extensions/runtime/third-party-runtime.js': { createThirdPartyStylesheetResolver: () => ({ resolveStylesheetUrl: (x) => x }) },
        './extensions/runtime/asset-loader.js': {
            createExtensionAssetLoader: () => ({
                addExtensionScript: onScriptLoad,
                addExtensionStyle: async () => {},
            }),
        },
        './extensions/runtime/resource-paths.js': {
            getExtensionResourceUrl: resourceUrl,
            isThirdPartyExtension: (ext) => String(ext || '').startsWith('third-party/'),
        },
        '../tauri/main/services/asset-loader/lazy-assets.js': {
            ensureJQueryUiLoaded: async () => {},
            ensureSelect2Loaded: async () => {},
        },
        '../tauri/main/services/drawer-runtime/drawer-hydrator.js': {
            ensureAllDrawersHydrated: async () => {},
        },
        '../tauri/main/services/tavern-helper/host-runtime-gate.js': {
            awaitScopedScriptRuntimeReconcile,
        },
    };

    const source = await fs.readFile(path.resolve(process.cwd(), 'src/scripts/extensions.js'), 'utf8');
    const { outputText } = ts.transpileModule(source, {
        compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
    });
    const extensions = {};
    runInNewContext(outputText, {
        exports: extensions,
        require: (specifier) => dependencies[specifier] ?? {},
        console: { debug: noop, log: noop, warn: noop, error: noop },
        setInterval: noop,
        clearInterval: noop,
        document: { body: {} },
        $: () => jquery,
        fetch: async (url) => {
            if (url === '/api/extensions/discover') {
                return { ok: true, json: async () => getDiscoveredEntries() };
            }
            for (const [extName, manifest] of Object.entries(manifestByName)) {
                if (url === resourceUrl(extName, 'manifest.json')) {
                    return { ok: true, json: async () => manifest };
                }
            }
            return { ok: false, status: 404, statusText: 'Not Found' };
        },
    });
    return extensions;
}

test('R3-05 (P1-R2-03): dynamic install of JS-Slash-Runner awaits native teardown 100% before third-party activation (sync & async teardown, real extensions.js wiring)', async () => {
    for (const mode of ['async-teardown', 'sync-teardown']) {
        const eventSource = createMockEventSource();
        /** @type {string[]} */
        const timeline = [];
        let discoveredEntries = [{ name: 'code-render', type: 'system' }];
        const manifestByName = {
            'code-render': { display_name: 'Code Render', js: 'index.js' },
            'third-party/JS-Slash-Runner': { display_name: 'JS-Slash-Runner', js: 'index.js' },
        };

        let scopedRuntimeAlive = false;
        let actionBarMounted = false;
        const forwardedEmits = [];

        const extensions = await loadRealExtensionsWithHostGate({
            eventSource,
            getDiscoveredEntries: () => discoveredEntries,
            manifestByName,
            onScriptLoad: async (name) => {
                if (name === 'third-party/JS-Slash-Runner') {
                    timeline.push('third-party-activate-start');
                    assert.equal(controller.isMounted(), false, `${mode}: native mount MUST be torn down before JS-Slash-Runner executes`);
                    assert.equal(scopedRuntimeAlive, false, `${mode}: ScopedScriptRuntime MUST be disposed before JS-Slash-Runner executes`);
                    assert.equal(actionBarMounted, false, `${mode}: ScriptActionBar MUST be unmounted before JS-Slash-Runner executes`);
                    assert.equal(eventSource.listenerCount(SAMPLE_EVENT_TYPES.MESSAGE_RECEIVED), 0, `${mode}: all 16 forwarded ST events MUST be detached`);
                }
            },
        });

        const controller = createTavernHelperHostRuntimeController({
            eventSource,
            eventTypes: SAMPLE_EVENT_TYPES,
            resolveGateState: () => resolveScopedScriptRuntimeGateState({
                loadExtensions: async () => /** @type {any} */ (extensions),
            }),
            registerReconciler: registerScopedScriptRuntimeReconciler,
            mountNativeRuntime: () => {
                scopedRuntimeAlive = true;
                actionBarMounted = true;
                const detachEvents = attachForwardedTavernEvents({
                    eventSource,
                    eventTypes: SAMPLE_EVENT_TYPES,
                    emitEvent: (evt, ...args) => forwardedEmits.push({ evt, args }),
                });
                return {
                    dispose() {
                        timeline.push('native-teardown-start');
                        const finishTeardown = () => {
                            detachEvents();
                            scopedRuntimeAlive = false;
                            actionBarMounted = false;
                            timeline.push('native-teardown-complete');
                        };
                        if (mode === 'async-teardown') {
                            return new Promise((resolve) => {
                                setTimeout(() => {
                                    finishTeardown();
                                    resolve();
                                }, 25);
                            });
                        }
                        finishTeardown();
                    },
                };
            },
        });

        try {
            // 1. Initial startup without JS-Slash-Runner -> native runtime is alive ('native')
            await extensions.startOfflineExtensionsDiscovery();
            controller.install();
            eventSource.emit(SAMPLE_EVENT_TYPES.APP_READY);
            await controller.reconcile();
            assert.equal(controller.getState(), SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE);
            assert.equal(controller.isMounted(), true);
            assert.equal(scopedRuntimeAlive, true);
            assert.equal(actionBarMounted, true);
            assert.equal(eventSource.listenerCount(SAMPLE_EVENT_TYPES.MESSAGE_RECEIVED), 1);

            // 2. Simulate dynamic install of JS-Slash-Runner via real extensions.loadExtensionSettings()
            discoveredEntries = [
                { name: 'code-render', type: 'system' },
                { name: 'third-party/JS-Slash-Runner', type: 'local' },
            ];
            await extensions.loadExtensionSettings({}, false, false);

            const teardownStartIdx = timeline.indexOf('native-teardown-start');
            const teardownCompleteIdx = timeline.indexOf('native-teardown-complete');
            const thirdPartyStartIdx = timeline.indexOf('third-party-activate-start');
            assert.ok(teardownStartIdx >= 0, `${mode}: native teardown must start`);
            assert.ok(teardownCompleteIdx > teardownStartIdx, `${mode}: native teardown must complete`);
            assert.ok(thirdPartyStartIdx > teardownCompleteIdx, `${mode}: native-teardown-complete MUST happen strictly before third-party-activate-start (timeline=${JSON.stringify(timeline)})`);
            assert.equal(controller.getState(), SCOPED_SCRIPT_RUNTIME_GATE_STATE.DELEGATED);
            assert.equal(controller.isMounted(), false);
            forwardedEmits.length = 0;
            eventSource.emit(SAMPLE_EVENT_TYPES.MESSAGE_RECEIVED, 99);
            assert.deepEqual(forwardedEmits, [], `${mode}: zero forwarded ST events after teardown`);
        } finally {
            await controller.dispose();
        }
    }

    // Also verify startup ChatSurface & deferred third-party activation entrypoints respect the pre-activation barrier
    for (const entrypoint of ['activateRequiredChatSurfaceExtensions', 'activateDeferredThirdPartyExtensions']) {
        const eventSource = createMockEventSource();
        /** @type {string[]} */
        const timeline = [];
        const discoveredEntries = [
            { name: 'code-render', type: 'system' },
            { name: 'third-party/JS-Slash-Runner', type: 'local' },
        ];
        let nativeMounted = false;
        const extensions = await loadRealExtensionsWithHostGate({
            eventSource,
            getDiscoveredEntries: () => discoveredEntries,
            manifestByName: {
                'code-render': { display_name: 'Code Render', js: 'index.js' },
                'third-party/JS-Slash-Runner': { display_name: 'JS-Slash-Runner', js: 'index.js' },
            },
            onScriptLoad: async (name) => {
                if (name === 'third-party/JS-Slash-Runner') {
                    timeline.push('third-party-activate-start');
                    assert.equal(nativeMounted, false, `${entrypoint}: native runtime MUST be torn down before activation`);
                }
            },
        });

        let allowNativeFirst = true;
        const controller = createTavernHelperHostRuntimeController({
            eventSource,
            eventTypes: SAMPLE_EVENT_TYPES,
            resolveGateState: async () => (allowNativeFirst
                ? SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE
                : resolveScopedScriptRuntimeGateState({ loadExtensions: async () => /** @type {any} */ (extensions) })),
            mountNativeRuntime: () => {
                nativeMounted = true;
                return {
                    async dispose() {
                        timeline.push('native-teardown-start');
                        await new Promise((r) => setTimeout(r, 15));
                        nativeMounted = false;
                        timeline.push('native-teardown-complete');
                    },
                };
            },
        });

        try {
            await controller.start();
            assert.equal(controller.isMounted(), true);

            allowNativeFirst = false;
            await extensions.startOfflineExtensionsDiscovery({ forceRefresh: true });
            await extensions[entrypoint]();

            assert.deepEqual(timeline, [
                'native-teardown-start',
                'native-teardown-complete',
                'third-party-activate-start',
            ], `${entrypoint}: strict teardown-before-activation order`);
        } finally {
            await controller.dispose();
        }
    }
});

test('R3-05: reconcile returns Promise<void>, coalesces concurrent barrier calls across async teardown & unknown transitions, and unregisters on dispose', async () => {
    const eventSource = createMockEventSource();
    /** @type {Array<(state: 'native' | 'delegated' | 'unknown') => void>} */
    const gateResolvers = [];
    /** @type {string[]} */
    const events = [];
    let releaseTeardown = () => {};

    const controller = createTavernHelperHostRuntimeController({
        eventSource,
        eventTypes: SAMPLE_EVENT_TYPES,
        resolveGateState: () => new Promise((resolve) => { gateResolvers.push(resolve); }),
        mountNativeRuntime: () => ({
            dispose() {
                events.push('teardown-start');
                return new Promise((resolve) => {
                    releaseTeardown = () => {
                        events.push('teardown-complete');
                        resolve();
                    };
                });
            },
        }),
    });

    const startPromise = controller.start();
    assert.equal(gateResolvers.length, 1);
    gateResolvers[0](SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE);
    assert.equal(await startPromise, undefined, 'reconcile/start MUST resolve to void');
    assert.equal(controller.isMounted(), true);

    // Start pass #2 (e.g. from lifecycle event) that is still awaiting gate inspection,
    // while pre-activation barrier coalesces on top and transitions to 'unknown' (fail-closed teardown).
    const firstReconcile = controller.reconcile({ resetRetries: true });
    let barrierResolved = false;
    const barrierPromise = awaitScopedScriptRuntimeReconcile({ resetRetries: true }).then(() => {
        barrierResolved = true;
        events.push('barrier-resolved');
    });

    assert.equal(gateResolvers.length, 2);
    // Pass #2 resolves stale 'native' -> coalesced pass #3 runs and resolves 'unknown' -> async teardown starts
    gateResolvers[1](SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE);
    await new Promise((r) => setTimeout(r, 10));
    assert.equal(gateResolvers.length, 3);
    assert.equal(barrierResolved, false, 'barrier MUST NOT resolve before coalesced pass converges');

    gateResolvers[2](SCOPED_SCRIPT_RUNTIME_GATE_STATE.UNKNOWN);
    await new Promise((r) => setTimeout(r, 10));
    assert.deepEqual(events, ['teardown-start']);
    assert.equal(barrierResolved, false, 'barrier MUST NOT resolve while async teardown is still pending');

    releaseTeardown();
    await Promise.all([firstReconcile, barrierPromise]);
    assert.deepEqual(events, ['teardown-start', 'teardown-complete', 'barrier-resolved']);
    assert.equal(controller.isMounted(), false);

    // Dispose unregisters reconciler so subsequent barrier calls do not invoke disposed controller
    await controller.dispose();
    const callsBefore = gateResolvers.length;
    await awaitScopedScriptRuntimeReconcile({ resetRetries: true });
    assert.equal(gateResolvers.length, callsBefore, 'disposed controller MUST be unregistered from global reconcilers');
});

test('P1-R3-01: synchronous throw during native teardown fails closed, preserves active mount, and blocks third-party extension activation', async () => {
    const eventSource = createMockEventSource();
    let discoveredEntries = [{ name: 'code-render', type: 'system' }];
    const manifestByName = {
        'code-render': { display_name: 'Code Render', js: 'index.js' },
        'third-party/JS-Slash-Runner': { display_name: 'JS-Slash-Runner', js: 'index.js' },
    };
    let thirdPartyActivationCalls = 0;
    let disposeAttempts = 0;
    let failTeardown = true;
    const syncError = new Error('native runtime sync teardown boom');
    const observedErrors = [];

    const extensions = await loadRealExtensionsWithHostGate({
        eventSource,
        getDiscoveredEntries: () => discoveredEntries,
        manifestByName,
        onScriptLoad: async (name) => {
            if (name === 'third-party/JS-Slash-Runner') thirdPartyActivationCalls += 1;
        },
    });

    const controller = createTavernHelperHostRuntimeController({
        eventSource,
        eventTypes: SAMPLE_EVENT_TYPES,
        resolveGateState: () => resolveScopedScriptRuntimeGateState({
            loadExtensions: async () => /** @type {any} */ (extensions),
        }),
        registerReconciler: registerScopedScriptRuntimeReconciler,
        onError: (err) => observedErrors.push(err),
        mountNativeRuntime: () => ({
            dispose() {
                disposeAttempts += 1;
                if (failTeardown) throw syncError;
            },
        }),
    });

    try {
        await extensions.startOfflineExtensionsDiscovery();
        await controller.start();
        assert.equal(controller.getState(), SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE);
        assert.equal(controller.isMounted(), true);

        // Dynamically install JS-Slash-Runner -> gate transitions to 'delegated'
        discoveredEntries = [
            { name: 'code-render', type: 'system' },
            { name: 'third-party/JS-Slash-Runner', type: 'local' },
        ];
        await extensions.startOfflineExtensionsDiscovery({ forceRefresh: true });

        // 1. Direct barrier MUST reject with the sync error and retain activeMount
        await assert.rejects(
            () => awaitScopedScriptRuntimeReconcile({ resetRetries: true }),
            (err) => err === syncError,
        );
        assert.equal(controller.getState(), SCOPED_SCRIPT_RUNTIME_GATE_STATE.DELEGATED);
        assert.equal(controller.isMounted(), true, 'failed sync teardown MUST preserve activeMount');
        assert.equal(disposeAttempts, 1);

        // 2. Real extensions.js entrypoints MUST fail-closed and NEVER activate third-party extension
        await assert.rejects(
            () => extensions.loadExtensionSettings({}, false, false),
            (err) => err === syncError,
        );
        // loadExtensionSettings emits EXTENSIONS_FIRST_LOAD (attempt #2) before activateExtensions barrier (attempt #3);
        // preserving activeMount ensures the barrier still retries and fails closed instead of silently succeeding.
        assert.equal(disposeAttempts, 3, 'failed lifecycle teardown MUST NOT clear activeMount before activation barrier');

        await assert.rejects(
            () => extensions.activateRequiredChatSurfaceExtensions(),
            (err) => err === syncError,
        );
        assert.equal(disposeAttempts, 4);

        await assert.rejects(
            () => extensions.activateDeferredThirdPartyExtensions(),
            (err) => err === syncError,
        );
        assert.equal(disposeAttempts, 5, 'preserved activeMount MUST be retried on every barrier call');

        assert.equal(thirdPartyActivationCalls, 0, 'third-party activation count MUST be strictly 0 on sync teardown failure');
        assert.equal(controller.isMounted(), true, 'activeMount MUST remain preserved across repeated failed teardowns');
        assert.ok(observedErrors.every((err) => err === syncError));
    } finally {
        failTeardown = false;
        await controller.dispose();
        assert.equal(controller.isMounted(), false);
    }
});

async function runRealBootstrapTeardownScenario({ failUnsub, failRuntimeDispose = false }) {
    const noop = () => {};
    const eventSource = createMockEventSource();
    let gateState = SCOPED_SCRIPT_RUNTIME_GATE_STATE.NATIVE;
    /** @type {string[]} */
    const cleanupOrder = [];
    let unsubAttempts = 0;
    let runtimeDisposeAttempts = 0;
    let actionBarUnmountAttempts = 0;
    let shouldFailUnsub = failUnsub;
    let shouldFailRuntime = failRuntimeDispose;
    const unsubError = new Error('unsubScopeChanged exploded');
    const runtimeError = new Error('runtime.dispose exploded');

    const mockRuntime = {
        dispose() {
            runtimeDisposeAttempts += 1;
            cleanupOrder.push('runtime.dispose');
            if (shouldFailRuntime) throw runtimeError;
        },
        reconcileScope: async () => {},
    };
    const mockActionBar = {
        unmount() {
            actionBarUnmountAttempts += 1;
            cleanupOrder.push('actionBar.unmount');
        },
    };
    const mockBridge = {
        setSettingsRevisionSyncHandler: noop,
        emitEvent: noop,
        onScriptScopeChanged() {
            return () => {
                unsubAttempts += 1;
                cleanupOrder.push('unsubScopeChanged');
                if (shouldFailUnsub) throw unsubError;
            };
        },
    };

    const formSheld = {
        firstChild: null,
        insertBefore(node) { node.parentElement = formSheld; },
    };
    const createdElements = new Map();
    const documentMock = {
        documentElement: { childElementCount: 0 },
        body: { append: noop },
        createElement() {
            const el = {
                id: '',
                parentElement: null,
                removed: false,
                style: { cssText: '' },
                setAttribute: noop,
                remove() {
                    el.removed = true;
                    cleanupOrder.push(`remove:${el.id}`);
                },
            };
            return new Proxy(el, {
                set(target, prop, value) {
                    target[prop] = value;
                    if (prop === 'id' && value) createdElements.set(value, target);
                    return true;
                },
            });
        },
        getElementById(id) {
            if (id === 'form_sheld') return formSheld;
            return createdElements.get(id) ?? null;
        },
    };

    /** @type {Map<string, () => void>} */
    const windowListeners = new Map();
    /** @type {Record<string, any>} */
    const windowMock = {
        location: { origin: 'http://localhost', search: '' },
        fetch: async () => ({}),
        addEventListener(evt, fn) { windowListeners.set(evt, fn); },
    };

    const noopModule = new Proxy({}, { get: () => noop });
    /** @type {Record<string, any>} */
    const dependencies = {
        '../../tauri-bridge.js': { invoke: async () => null },
        '../../scripts/events.js': { eventSource, event_types: SAMPLE_EVENT_TYPES },
        './context.js': {
            createTauriMainContext: () => ({
                safeInvoke: noop, invalidateInvoke: noop, invalidateInvokeAll: noop,
                flushInvokes: noop, flushAllInvokes: noop, invokeBroker: {},
            }),
        },
        './download-bridge.js': { createDownloadBridge: () => ({ patchWindow: noop }) },
        './interceptors.js': { createInterceptors: () => ({ patchFetch: noop, patchJQueryAjax: noop }) },
        './router.js': { createRouteRegistry: () => ({ canHandle: () => false, bodyMode: () => 'none', handle: async () => null }) },
        '../../scripts/util/host-identity.js': { hostPlatform: () => 'macos', isDesktopHost: () => false, isMobileHost: () => false },
        './kernel/tracing/trace.js': { createTraceIdFactory: () => () => 'trace-1', DEFAULT_TRACE_HEADER: 'x-trace-id' },
        './api/tavern-helper.js': { installTavernHelperApi: (api) => { api.tavernHelper = mockBridge; } },
        './bootstrap/initialize-tauri-integration.js': { initializeTauriIntegration: async () => {} },
        './services/dom-observer/document-observer-hub.js': { subscribeDocumentObserver: () => noop },
        './services/tavern-helper/scoped-script-runtime.js': { createScopedScriptRuntime: () => mockRuntime },
        './services/tavern-helper/scoped-script-utils.js': { buildScopedRuntimeContextAndFallback: () => ({ ctx: {}, fallback: {} }) },
        './services/tavern-helper/host-runtime-gate.js': {
            attachForwardedTavernEvents,
            createTavernHelperHostRuntimeController,
            registerScopedScriptRuntimeReconciler,
            resolveScopedScriptRuntimeGateState: async () => gateState,
        },
        './services/tavern-helper/mirror-validation.js': {
            refreshScopedRuntimeWithSnapshot: async () => {},
            syncScopedRuntimeWithSnapshot: async () => {},
        },
        './services/web-storage/web-storage.js': { runScheduledWebStorageCleanup: async () => {} },
        '../../scripts/tauri/setting/dist/script-action-bar.bundle.js': { mountScriptActionBar: () => mockActionBar },
        '../../scripts/util/window-layout.js': { installWindowLayout: async () => {} },
        './services/dynamic-theme/install.js': { installDynamicTheme: noop },
        '../../scripts/tauri/setting/setting-panel.js': { installTauriTavernSettingsPanel: noop },
        '../../scripts/tauri/setting/web-storage.js': { installWebStorage: noop },
        '../../scripts/tauri/generation-params/panel.js': { installGenerationParamsPanel: noop },
    };

    const source = await fs.readFile(path.resolve(process.cwd(), 'src/tauri/main/bootstrap.js'), 'utf8');
    const { outputText } = ts.transpileModule(source, {
        compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 },
    });
    /** @type {Record<string, any>} */
    const exportsObj = {};
    runInNewContext(outputText, {
        exports: exportsObj,
        require: (specifier) => dependencies[specifier] ?? noopModule,
        window: windowMock,
        document: documentMock,
        Element: class {},
        HTMLIFrameElement: class {},
        AggregateError,
        Error,
        Set,
        Map,
        Object,
        Promise,
        URLSearchParams,
        setTimeout,
        clearTimeout,
        setInterval: noop,
        clearInterval: noop,
        console: { debug: noop, log: noop, warn: noop, error: noop },
    });

    exportsObj.bootstrapTauriMain();
    eventSource.emit(SAMPLE_EVENT_TYPES.APP_READY);
    await new Promise((r) => setTimeout(r, 15));

    return {
        eventSource,
        windowMock,
        createdElements,
        mockRuntime,
        cleanupOrder,
        unsubError,
        runtimeError,
        setGateState: (next) => { gateState = next; },
        setFailFlags: ({ unsub, runtime }) => {
            if (typeof unsub === 'boolean') shouldFailUnsub = unsub;
            if (typeof runtime === 'boolean') shouldFailRuntime = runtime;
        },
        getCounts: () => ({ unsubAttempts, runtimeDisposeAttempts, actionBarUnmountAttempts }),
        async cleanupController() {
            shouldFailUnsub = false;
            shouldFailRuntime = false;
            gateState = SCOPED_SCRIPT_RUNTIME_GATE_STATE.DELEGATED;
            await awaitScopedScriptRuntimeReconcile({ resetRetries: true });
            windowListeners.get('beforeunload')?.();
            await new Promise((r) => setTimeout(r, 10));
        },
    };
}

test('P1-R3-01: asynchronous reject during native teardown fails closed and bootstrap.js runs all cleanup steps despite unsubScopeChanged throw', async () => {
    // Part 1: Async rejected teardown blocks third-party activation via real extensions.js & preserves activeMount
    {
        const eventSource = createMockEventSource();
        let discoveredEntries = [{ name: 'code-render', type: 'system' }];
        const manifestByName = {
            'code-render': { display_name: 'Code Render', js: 'index.js' },
            'third-party/JS-Slash-Runner': { display_name: 'JS-Slash-Runner', js: 'index.js' },
        };
        let thirdPartyActivationCalls = 0;
        let disposeAttempts = 0;
        let failTeardown = true;
        const asyncError = new Error('native runtime async teardown rejected');

        const extensions = await loadRealExtensionsWithHostGate({
            eventSource,
            getDiscoveredEntries: () => discoveredEntries,
            manifestByName,
            onScriptLoad: async (name) => {
                if (name === 'third-party/JS-Slash-Runner') thirdPartyActivationCalls += 1;
            },
        });

        const controller = createTavernHelperHostRuntimeController({
            eventSource,
            eventTypes: SAMPLE_EVENT_TYPES,
            resolveGateState: () => resolveScopedScriptRuntimeGateState({
                loadExtensions: async () => /** @type {any} */ (extensions),
            }),
            registerReconciler: registerScopedScriptRuntimeReconciler,
            onError: () => {},
            mountNativeRuntime: () => ({
                dispose() {
                    disposeAttempts += 1;
                    return new Promise((resolve, reject) => {
                        setTimeout(() => {
                            if (failTeardown) reject(asyncError);
                            else resolve();
                        }, 15);
                    });
                },
            }),
        });

        try {
            await extensions.startOfflineExtensionsDiscovery();
            await controller.start();
            assert.equal(controller.isMounted(), true);

            discoveredEntries = [
                { name: 'code-render', type: 'system' },
                { name: 'third-party/JS-Slash-Runner', type: 'local' },
            ];
            await extensions.startOfflineExtensionsDiscovery({ forceRefresh: true });

            // Concurrent barrier calls coalesce onto the same async teardown and BOTH reject
            const [res1, res2] = await Promise.allSettled([
                awaitScopedScriptRuntimeReconcile({ resetRetries: true }),
                awaitScopedScriptRuntimeReconcile({ resetRetries: true }),
            ]);
            assert.equal(res1.status, 'rejected');
            assert.equal(res1.reason, asyncError);
            assert.equal(res2.status, 'rejected');
            assert.equal(res2.reason, asyncError);
            assert.equal(disposeAttempts, 1, 'concurrent barrier calls MUST coalesce onto in-flight async teardown');
            assert.equal(controller.isMounted(), true, 'failed async teardown MUST preserve activeMount');

            // Real extensions.js path MUST fail-closed and NEVER activate third-party extension
            await assert.rejects(
                () => extensions.loadExtensionSettings({}, false, false),
                (err) => err === asyncError,
            );
            assert.equal(thirdPartyActivationCalls, 0, 'third-party activation count MUST be strictly 0 on async teardown rejection');
            assert.equal(controller.isMounted(), true);
            assert.equal(disposeAttempts, 2);
        } finally {
            failTeardown = false;
            await controller.dispose();
            assert.equal(controller.isMounted(), false);
        }
    }

    // Part 2: Real bootstrap.js dispose() runs runtime.dispose(), actionBar.unmount(), DOM & global cleanup even when unsubScopeChanged() throws
    {
        const scenario = await runRealBootstrapTeardownScenario({ failUnsub: true, failRuntimeDispose: false });
        try {
            assert.equal(scenario.windowMock.__tauritavernScopedScriptRuntime, scenario.mockRuntime);
            assert.equal(scenario.windowMock.__TAURITAVERN__.services.scopedScriptRuntime, scenario.mockRuntime);
            assert.ok(scenario.eventSource.listenerCount(SAMPLE_EVENT_TYPES.MESSAGE_RECEIVED) >= 2);

            scenario.setGateState(SCOPED_SCRIPT_RUNTIME_GATE_STATE.DELEGATED);

            // First teardown: unsubScopeChanged throws, yet runtime.dispose + actionBar.unmount + DOM + global cleanup MUST ALL run, and error MUST propagate!
            await assert.rejects(
                () => awaitScopedScriptRuntimeReconcile({ resetRetries: true }),
                (err) => err === scenario.unsubError,
            );

            assert.equal(scenario.getCounts().unsubAttempts, 1);
            assert.equal(scenario.getCounts().runtimeDisposeAttempts, 1, 'runtime.dispose() MUST run even after unsubScopeChanged() throws');
            assert.equal(scenario.getCounts().actionBarUnmountAttempts, 1, 'actionBar.unmount() MUST run even after unsubScopeChanged() throws');
            assert.equal(scenario.createdElements.get('tt-script-action-bar-root')?.removed, true);
            assert.equal(scenario.createdElements.get('tt-scoped-script-host')?.removed, true);
            assert.equal(scenario.windowMock.__tauritavernScopedScriptRuntime, undefined);
            assert.equal(scenario.windowMock.__TAURITAVERN__.services.scopedScriptRuntime, null);
            assert.equal(scenario.eventSource.listenerCount(SAMPLE_EVENT_TYPES.MESSAGE_RECEIVED), 0);
            assert.equal(scenario.eventSource.listenerCount(SAMPLE_EVENT_TYPES.CHAT_CHANGED), 0);
            assert.ok(
                scenario.cleanupOrder.indexOf('unsubScopeChanged') < scenario.cleanupOrder.indexOf('runtime.dispose'),
                'runtime.dispose() runs after unsubScopeChanged() without being skipped',
            );

            // Second barrier call MUST still fail-closed (bootstrap dispose MUST NOT short-circuit to success after failed teardown)
            await assert.rejects(
                () => awaitScopedScriptRuntimeReconcile({ resetRetries: true }),
                (err) => err === scenario.unsubError,
            );
            assert.equal(scenario.getCounts().unsubAttempts, 2, 'failed step MUST be retried on subsequent teardown attempt');
            assert.equal(scenario.getCounts().runtimeDisposeAttempts, 1, 'already-succeeded cleanup step is not duplicated');
        } finally {
            await scenario.cleanupController();
        }
    }

    // Part 3: Multiple failures in bootstrap.js dispose() throw AggregateError containing all collected errors after attempting every remaining step
    {
        const scenario = await runRealBootstrapTeardownScenario({ failUnsub: true, failRuntimeDispose: true });
        try {
            scenario.setGateState(SCOPED_SCRIPT_RUNTIME_GATE_STATE.DELEGATED);
            await assert.rejects(
                () => awaitScopedScriptRuntimeReconcile({ resetRetries: true }),
                (err) => err instanceof AggregateError
                    && err.errors.length === 2
                    && err.errors[0] === scenario.unsubError
                    && err.errors[1] === scenario.runtimeError,
            );
            assert.equal(scenario.getCounts().runtimeDisposeAttempts, 1);
            assert.equal(scenario.getCounts().actionBarUnmountAttempts, 1, 'actionBar.unmount() MUST still run even when both unsubScopeChanged and runtime.dispose throw');
            assert.equal(scenario.createdElements.get('tt-scoped-script-host')?.removed, true);
            assert.equal(scenario.windowMock.__tauritavernScopedScriptRuntime, undefined);
        } finally {
            await scenario.cleanupController();
        }
    }
});

test('P1-R4-01: real createScopedScriptRuntime() isolates failing handles across scopes, blocks third-party activation across retries, and avoids duplicate disposal', async () => {
    const eventSource = createMockEventSource();
    let discoveredEntries = [{ name: 'code-render', type: 'system' }];
    const manifestByName = {
        'code-render': { display_name: 'Code Render', js: 'index.js' },
        'third-party/JS-Slash-Runner': { display_name: 'JS-Slash-Runner', js: 'index.js' },
    };
    let thirdPartyActivationCalls = 0;

    const extensions = await loadRealExtensionsWithHostGate({
        eventSource,
        getDiscoveredEntries: () => discoveredEntries,
        manifestByName,
        onScriptLoad: async (name) => {
            if (name === 'third-party/JS-Slash-Runner') thirdPartyActivationCalls += 1;
        },
    });

    const mkScript = (scopeKind, ownerId, id) => ({
        scopeKind,
        ownerId,
        id,
        name: id,
        enabled: true,
        effectiveEnabled: true,
        isFolder: false,
        content: `console.log(${JSON.stringify(id)});`,
        contentSha256: `sha-${id}`,
        approvedSha256: `sha-${id}`,
        buttonEnabled: true,
        buttons: [{ name: 'Run', visible: true }],
        data: {},
    });

    const scriptsByScope = {
        global: [mkScript('global', '', 'global-ok')],
        preset: [mkScript('preset', 'PresetA', 'preset-flaky')],
        character: [
            mkScript('character', 'Alice', 'char-ok'),
            mkScript('character', 'Alice', 'char-flaky'),
        ],
    };

    const unsubError = new Error('unsubScopeChanged boom');
    const charError = new Error('char-flaky handle dispose boom');
    const presetError = new Error('preset-flaky handle dispose boom');
    let failUnsub = true;
    let failPreset = true;
    let failChar = true;
    let unsubScopeCalls = 0;
    let stateNotificationsAfterTeardown = 0;
    let violationsAfterTeardown = 0;
    let teardownStarted = false;
    let mountSandboxCalls = 0;
    /** @type {Record<string, number>} */
    const disposeCalls = { 'global-ok': 0, 'preset-flaky': 0, 'char-ok': 0, 'char-flaky': 0 };
    /** @type {Record<string, (v: { code: string; message: string; operation: string }) => void>} */
    const violationHooks = {};

    const bridge = {
        listScopeScripts: async (scope) => scriptsByScope[scope] ?? [],
        onScriptScopeChanged: () => () => {
            unsubScopeCalls += 1;
            if (failUnsub) throw unsubError;
        },
    };

    /** @type {ReturnType<typeof createScopedScriptRuntime> | null} */
    let liveRuntime = null;
    const controller = createTavernHelperHostRuntimeController({
        eventSource,
        eventTypes: SAMPLE_EVENT_TYPES,
        resolveGateState: () => resolveScopedScriptRuntimeGateState({
            loadExtensions: async () => /** @type {any} */ (extensions),
        }),
        registerReconciler: registerScopedScriptRuntimeReconciler,
        onError: () => {},
        mountNativeRuntime: () => {
            const runtime = createScopedScriptRuntime({
                container: /** @type {any} */ ({ append() {} }),
                bridge: /** @type {any} */ (bridge),
                subscribeScopeChanges: true,
                onStateChange: () => { if (teardownStarted) stateNotificationsAfterTeardown += 1; },
                onViolation: () => { if (teardownStarted) violationsAfterTeardown += 1; },
                mountSandbox: (opts) => {
                    mountSandboxCalls += 1;
                    const scriptId = String(opts.context?.scriptId ?? '');
                    if (opts.onViolation) violationHooks[scriptId] = opts.onViolation;
                    return /** @type {any} */ ({
                        iframe: {},
                        updateContext: () => opts.contextEpoch ?? 0,
                        syncMirror: () => {},
                        emitEvent: () => {},
                        sendEvent: () => {},
                        dispose() {
                            disposeCalls[scriptId] = (disposeCalls[scriptId] ?? 0) + 1;
                            if (scriptId === 'char-flaky' && failChar) throw charError;
                            if (scriptId === 'preset-flaky' && failPreset) throw presetError;
                        },
                    });
                },
            });
            liveRuntime = runtime;
            return { dispose: () => runtime.dispose() };
        },
    });

    try {
        await extensions.startOfflineExtensionsDiscovery();
        await controller.start();
        assert.equal(controller.isMounted(), true);
        assert.ok(liveRuntime);

        await liveRuntime.syncContext({ stableChatId: 'chat-r4', characterId: 'Alice', presetName: 'PresetA' });
        assert.equal(mountSandboxCalls, 4, 'all 4 approved scripts across 3 scopes must be mounted');

        // Install JS-Slash-Runner -> gate switches to 'delegated'
        discoveredEntries = [
            { name: 'code-render', type: 'system' },
            { name: 'third-party/JS-Slash-Runner', type: 'local' },
        ];
        await extensions.startOfflineExtensionsDiscovery({ forceRefresh: true });

        // Call 1 to activateDeferredThirdPartyExtensions() fires EXTENSIONS_FIRST_LOAD (teardown attempt #1)
        // AND then runs the activateExtensions() barrier (teardown attempt #2).
        // Both attempts MUST fail closed without activating JS-Slash-Runner, and already-disposed handles MUST only run ONCE!
        teardownStarted = true;
        await assert.rejects(
            () => extensions.activateDeferredThirdPartyExtensions(),
            (err) => err instanceof AggregateError
                && err.errors.length === 3
                && err.errors.includes(unsubError)
                && err.errors.includes(charError)
                && err.errors.includes(presetError),
        );
        assert.equal(thirdPartyActivationCalls, 0, 'call 1 failure: third-party activation MUST be 0');
        assert.equal(controller.isMounted(), true, 'call 1 failure: activeMount MUST stay preserved');
        assert.equal(unsubScopeCalls, 2, 'unsubScope ran on lifecycle event (#1) and retried on activation barrier (#2)');
        assert.deepEqual(
            disposeCalls,
            { 'global-ok': 1, 'preset-flaky': 2, 'char-ok': 1, 'char-flaky': 2 },
            'succeeded handles (global-ok, char-ok) MUST run strictly once even when activation barrier retries failed handles',
        );

        // Verify runtime already stopped accepting new work immediately after attempt 1 began
        const mountsBeforeNewWork = mountSandboxCalls;
        let lateSubNotified = 0;
        liveRuntime.subscribe(() => { lateSubNotified += 1; });
        await liveRuntime.syncContext({ stableChatId: 'chat-r4-new', characterId: 'Alice', presetName: 'PresetA' });
        await liveRuntime.reconcileScope('global', '');
        assert.equal(liveRuntime.refreshMirror({ revision: 99 }), false);
        assert.equal(liveRuntime.triggerButton('char-flaky', 'Run'), false);
        violationHooks['char-flaky']?.({ code: 'LATE', message: 'late', operation: 'op' });
        assert.equal(mountSandboxCalls, mountsBeforeNewWork, 'disposing runtime MUST NOT mount any new sandboxes');
        assert.equal(stateNotificationsAfterTeardown, 0, 'disposing runtime MUST NOT emit state notifications');
        assert.equal(violationsAfterTeardown, 0, 'disposing runtime MUST NOT emit late violations');
        assert.equal(lateSubNotified, 0);

        // Call 2 (attempt #3): unsubScope & preset-flaky recover, char-flaky STILL fails -> MUST NOT return false success!
        failUnsub = false;
        failPreset = false;
        await assert.rejects(
            () => extensions.activateDeferredThirdPartyExtensions(),
            (err) => err === charError,
        );
        assert.equal(thirdPartyActivationCalls, 0, 'call 2 persistent failure: third-party activation MUST still be 0');
        assert.equal(controller.isMounted(), true, 'call 2 persistent failure: activeMount MUST stay preserved');
        assert.equal(unsubScopeCalls, 3, 'failed unsubScope retried and succeeded on attempt #3');
        assert.deepEqual(
            disposeCalls,
            { 'global-ok': 1, 'preset-flaky': 3, 'char-ok': 1, 'char-flaky': 3 },
            'already-disposed handles (global-ok, char-ok) MUST NOT be disposed again; failed handles MUST be retried',
        );

        // Call 3 (attempt #4): char-flaky recovers -> remaining resource cleaned, third-party activation now allowed!
        failChar = false;
        await extensions.activateDeferredThirdPartyExtensions();
        assert.equal(controller.isMounted(), false, 'activeMount cleared only after full cleanup succeeds');
        assert.equal(thirdPartyActivationCalls, 1, 'third-party activation MUST proceed once teardown fully succeeds');
        assert.equal(unsubScopeCalls, 3, 'succeeded unsubScope MUST NOT run again on attempt #4');
        assert.deepEqual(
            disposeCalls,
            { 'global-ok': 1, 'preset-flaky': 3, 'char-ok': 1, 'char-flaky': 4 },
            'only the previously failing char-flaky handle should be retried on attempt #4',
        );
        assert.deepEqual(liveRuntime.getSnapshot().activeScripts, []);

        // Extra dispose() after full completion is a strict idempotent no-op
        liveRuntime.dispose();
        assert.equal(unsubScopeCalls, 3);
        assert.deepEqual(disposeCalls, { 'global-ok': 1, 'preset-flaky': 3, 'char-ok': 1, 'char-flaky': 4 });
    } finally {
        failUnsub = false;
        failPreset = false;
        failChar = false;
        await controller.dispose();
    }
});

test('P1-R4-01: real mountTavernHelperSandbox() inside real createScopedScriptRuntime() retries failed sandbox cleanup steps without false success or duplicate disposal', async () => {
    const prevDoc = globalThis.document;
    const prevWin = globalThis.window;
    const prevMC = globalThis.MessageChannel;

    const winListeners = new Map();
    const removeWinListenerCalls = [];
    const createdIframes = [];
    const createdPorts = [];
    const bridgeEventUnsubs = [];
    const mirrorUnsubs = [];

    let failFlakyUnsubBridge = true;
    let failFlakyPortClose = true;
    let failFlakyIframeRemove = true;
    const unsubBridgeError = new Error('sandbox unsubscribeBridgeEvents boom');
    const portCloseError = new Error('sandbox hostPort.close boom');
    const iframeRemoveError = new Error('sandbox iframe.remove boom');

    const eventSource = createMockEventSource();
    let discoveredEntries = [{ name: 'code-render', type: 'system' }];
    const manifestByName = {
        'code-render': { display_name: 'Code Render', js: 'index.js' },
        'third-party/JS-Slash-Runner': { display_name: 'JS-Slash-Runner', js: 'index.js' },
    };
    let thirdPartyActivationCalls = 0;

    let controller = null;
    try {
        globalThis.window = /** @type {any} */ ({
            addEventListener(type, fn) {
                const list = winListeners.get(type) || [];
                list.push(fn);
                winListeners.set(type, list);
            },
            removeEventListener(type, fn) {
                removeWinListenerCalls.push({ type, fn });
                const list = winListeners.get(type) || [];
                const idx = list.indexOf(fn);
                if (idx !== -1) list.splice(idx, 1);
            },
        });
        globalThis.document = /** @type {any} */ ({
            createElement() {
                const idx = createdIframes.length;
                const rec = {
                    index: idx,
                    style: {},
                    attrs: {},
                    srcdoc: '',
                    removeAttrCalls: 0,
                    removeCalls: 0,
                    contentWindow: { postMessage() {} },
                    setAttribute(k, v) { rec.attrs[k] = v; },
                    removeAttribute(k) {
                        if (k === 'srcdoc') rec.removeAttrCalls += 1;
                        delete rec.attrs[k];
                    },
                    remove() {
                        rec.removeCalls += 1;
                        if (idx === 1 && failFlakyIframeRemove) throw iframeRemoveError;
                    },
                };
                createdIframes.push(rec);
                return rec;
            },
        });
        globalThis.MessageChannel = /** @type {any} */ (class {
            constructor() {
                const idx = createdPorts.length;
                const port1 = {
                    index: idx,
                    onmessage: null,
                    closeCalls: 0,
                    start() {},
                    postMessage() {},
                    close() {
                        port1.closeCalls += 1;
                        if (idx === 1 && failFlakyPortClose) throw portCloseError;
                    },
                };
                createdPorts.push(port1);
                this.port1 = port1;
                this.port2 = { onmessage: null, start() {}, close() {}, postMessage() {} };
            }
        });

        const extensions = await loadRealExtensionsWithHostGate({
            eventSource,
            getDiscoveredEntries: () => discoveredEntries,
            manifestByName,
            onScriptLoad: async (name) => {
                if (name === 'third-party/JS-Slash-Runner') thirdPartyActivationCalls += 1;
            },
        });

        const globalScripts = [
            {
                scopeKind: 'global', ownerId: '', id: 'sandbox-ok', name: 'sandbox-ok',
                enabled: true, effectiveEnabled: true, isFolder: false,
                content: 'console.log("ok");', contentSha256: 'sha-ok', approvedSha256: 'sha-ok',
                buttonEnabled: false, buttons: [], data: {},
            },
            {
                scopeKind: 'global', ownerId: '', id: 'sandbox-flaky', name: 'sandbox-flaky',
                enabled: true, effectiveEnabled: true, isFolder: false,
                content: 'console.log("flaky");', contentSha256: 'sha-flaky', approvedSha256: 'sha-flaky',
                buttonEnabled: false, buttons: [], data: {},
            },
        ];

        const bridge = {
            listScopeScripts: async (scope) => (scope === 'global' ? globalScripts : []),
            subscribeEvents: () => {
                const idx = bridgeEventUnsubs.length;
                const state = { calls: 0 };
                bridgeEventUnsubs.push(state);
                return () => {
                    state.calls += 1;
                    if (idx === 1 && failFlakyUnsubBridge) throw unsubBridgeError;
                };
            },
            onMirrorSync: () => {
                const state = { calls: 0 };
                mirrorUnsubs.push(state);
                return () => { state.calls += 1; };
            },
            getContextSnapshot: async () => null,
        };

        /** @type {ReturnType<typeof createScopedScriptRuntime> | null} */
        let liveRuntime = null;
        controller = createTavernHelperHostRuntimeController({
            eventSource,
            eventTypes: SAMPLE_EVENT_TYPES,
            resolveGateState: () => resolveScopedScriptRuntimeGateState({
                loadExtensions: async () => /** @type {any} */ (extensions),
            }),
            registerReconciler: registerScopedScriptRuntimeReconciler,
            onError: () => {},
            mountNativeRuntime: () => {
                const runtime = createScopedScriptRuntime({
                    container: /** @type {any} */ ({ append() {}, prepend() {} }),
                    bridge: /** @type {any} */ (bridge),
                    subscribeScopeChanges: false,
                    mountSandbox: (opts) => mountTavernHelperSandbox({ ...opts, reportError: () => {} }),
                });
                liveRuntime = runtime;
                return { dispose: () => runtime.dispose() };
            },
        });

        await extensions.startOfflineExtensionsDiscovery();
        await controller.start();
        assert.ok(liveRuntime);
        await liveRuntime.syncContext({ stableChatId: 'chat-sandbox-r4' });
        assert.equal(createdIframes.length, 2, 'two real sandboxes must be created');

        // Complete handshake for both sandboxes so both acquire real hostPorts
        for (const iframeRec of createdIframes) {
            const cfgMatch = /const CFG = (\{[\s\S]*?\});\n/.exec(iframeRec.srcdoc);
            assert.ok(cfgMatch);
            const cfg = JSON.parse(cfgMatch[1]);
            for (const listener of (winListeners.get('message') || []).slice()) {
                listener({ source: iframeRec.contentWindow, data: { type: 'tt-th:ready', nonce: cfg.nonce } });
            }
        }
        assert.equal(createdPorts.length, 2, 'both sandboxes must establish hostPort');

        // Install JS-Slash-Runner -> gate transitions to 'delegated'
        discoveredEntries = [
            { name: 'code-render', type: 'system' },
            { name: 'third-party/JS-Slash-Runner', type: 'local' },
        ];
        await extensions.startOfflineExtensionsDiscovery({ forceRefresh: true });

        // Call 1 fires EXTENSIONS_FIRST_LOAD (attempt #1) + activateExtensions barrier (attempt #2):
        // sandbox-ok fully cleans up ONCE; sandbox-flaky fails on unsubBridge + port.close + iframe.remove on both attempts
        await assert.rejects(
            () => extensions.activateDeferredThirdPartyExtensions(),
            (err) => err instanceof AggregateError
                && err.errors.length === 3
                && err.errors.includes(unsubBridgeError)
                && err.errors.includes(portCloseError)
                && err.errors.includes(iframeRemoveError),
        );
        assert.equal(thirdPartyActivationCalls, 0);
        assert.equal(controller.isMounted(), true);
        // sandbox-ok (index 0) completely disposed strictly once across both attempts
        assert.equal(bridgeEventUnsubs[0].calls, 1);
        assert.equal(mirrorUnsubs[0].calls, 1);
        assert.equal(createdPorts[0].closeCalls, 1);
        assert.equal(createdIframes[0].removeAttrCalls, 1);
        assert.equal(createdIframes[0].removeCalls, 1);
        // sandbox-flaky (index 1) ran succeeded steps strictly once and retried failed steps across #1 and #2
        assert.equal(bridgeEventUnsubs[1].calls, 2);
        assert.equal(mirrorUnsubs[1].calls, 1);
        assert.equal(createdPorts[1].closeCalls, 2);
        assert.equal(createdIframes[1].removeAttrCalls, 1);
        assert.equal(createdIframes[1].removeCalls, 2);
        const winRemovesAfterAttempt1 = removeWinListenerCalls.length;

        // Call 2 (attempt #3): unsubBridge & port.close recover, iframe.remove STILL fails -> MUST stay blocked!
        failFlakyUnsubBridge = false;
        failFlakyPortClose = false;
        await assert.rejects(
            () => extensions.activateDeferredThirdPartyExtensions(),
            (err) => err === iframeRemoveError,
        );
        assert.equal(thirdPartyActivationCalls, 0, 'call 2: third-party activation MUST still be 0');
        assert.equal(controller.isMounted(), true);
        // sandbox-ok MUST NOT be touched again
        assert.equal(bridgeEventUnsubs[0].calls, 1);
        assert.equal(createdPorts[0].closeCalls, 1);
        assert.equal(createdIframes[0].removeCalls, 1);
        // sandbox-flaky retried ONLY previously failed steps (not mirrorUnsub, winListener, or srcdoc clear)
        assert.equal(bridgeEventUnsubs[1].calls, 3);
        assert.equal(createdPorts[1].closeCalls, 3);
        assert.equal(createdIframes[1].removeCalls, 3);
        assert.equal(mirrorUnsubs[1].calls, 1, 'already-succeeded unsubMirror MUST NOT repeat');
        assert.equal(createdIframes[1].removeAttrCalls, 1, 'already-succeeded srcdoc clear MUST NOT repeat');
        assert.equal(removeWinListenerCalls.length, winRemovesAfterAttempt1, 'already-succeeded removeEventListener MUST NOT repeat');

        // Call 3 (attempt #4): iframe.remove recovers -> teardown completes and third-party activation unblocks!
        failFlakyIframeRemove = false;
        await extensions.activateDeferredThirdPartyExtensions();
        assert.equal(controller.isMounted(), false);
        assert.equal(thirdPartyActivationCalls, 1, 'third-party activation MUST succeed once sandbox teardown finishes');
        assert.equal(bridgeEventUnsubs[1].calls, 3, 'succeeded unsubBridge MUST NOT repeat on attempt #4');
        assert.equal(createdPorts[1].closeCalls, 3, 'succeeded port.close MUST NOT repeat on attempt #4');
        assert.equal(createdIframes[1].removeCalls, 4, 'only failed iframe.remove retried on attempt #4');
        assert.equal(mirrorUnsubs[1].calls, 1);
        assert.equal(createdIframes[1].removeAttrCalls, 1);

        // Extra dispose() is strictly idempotent
        liveRuntime.dispose();
        assert.equal(createdIframes[1].removeCalls, 4);
    } finally {
        failFlakyUnsubBridge = false;
        failFlakyPortClose = false;
        failFlakyIframeRemove = false;
        if (controller) await controller.dispose();
        globalThis.document = prevDoc;
        globalThis.window = prevWin;
        globalThis.MessageChannel = prevMC;
    }
});
