import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import path from 'node:path';
import { test } from 'node:test';
import { runInNewContext } from 'node:vm';
import ts from 'typescript';

import {
    attachForwardedTavernEvents,
    getForwardedTavernEvents, createTavernHelperHostRuntimeController,
    awaitScopedScriptRuntimeReconcile, resolveScopedScriptRuntimeGateState,
} from '../src/tauri/main/services/tavern-helper/host-runtime-gate.js';
import { mountTavernHelperSandbox } from '../src/tauri/main/services/tavern-helper/sandbox-host-controller.js';
import { createScopedScriptRuntime } from '../src/tauri/main/services/tavern-helper/scoped-script-runtime.js';

const SAMPLE_EVENT_TYPES = {
    APP_READY: 'app_ready',
    EXTENSIONS_FIRST_LOAD: 'extensions_first_load',
    EXTENSION_SETTINGS_LOADED: 'extension_settings_loaded',
    SETTINGS_LOADED_AFTER: 'settings_loaded_after',
    SETTINGS_UPDATED: 'settings_updated',
    CHARACTER_MESSAGE_RENDERED: 'character_message_rendered',
    USER_MESSAGE_RENDERED: 'user_message_rendered',
    PRESET_CHANGED: 'preset_changed',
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

test('attachForwardedTavernEvents registers all ST events, sanitizes payloads, and isolates failing detaches across retries', () => {
    const events = getForwardedTavernEvents(SAMPLE_EVENT_TYPES);
    assert.equal(events.length, 20);

    const eventSource = createMockEventSource();
    const emitted = [];
    const detach = attachForwardedTavernEvents({
        eventSource,
        eventTypes: SAMPLE_EVENT_TYPES,
        emitEvent: (evt, ...args) => emitted.push({ evt, args }),
    });

    assert.equal(eventSource.listeners.size, 20);
    for (const evt of events) {
        assert.equal(eventSource.listenerCount(evt), 1);
    }

    eventSource.emit(SAMPLE_EVENT_TYPES.MESSAGE_RECEIVED, 3, { ok: true, dropFn: () => {} });
    assert.deepEqual(emitted, [
        { evt: SAMPLE_EVENT_TYPES.MESSAGE_RECEIVED, args: [3, { ok: true }] },
    ]);

    // Simulate a flaky removeListener for one event: other events MUST still detach, and retry detaches only the remaining 1.
    let failChatChanged = true;
    const removeCalls = new Map();
    const origRemove = eventSource.removeListener.bind(eventSource);
    const removeError = new Error('removeListener chat_id_changed boom');
    eventSource.removeListener = (evt, fn) => {
        removeCalls.set(evt, (removeCalls.get(evt) ?? 0) + 1);
        if (evt === SAMPLE_EVENT_TYPES.CHAT_CHANGED && failChatChanged) {
            throw removeError;
        }
        origRemove(evt, fn);
    };

    assert.throws(() => detach(), (err) => err === removeError);
    assert.equal(eventSource.listenerCount(SAMPLE_EVENT_TYPES.CHAT_CHANGED), 1);
    for (const evt of events) {
        if (evt !== SAMPLE_EVENT_TYPES.CHAT_CHANGED) {
            assert.equal(eventSource.listenerCount(evt), 0);
            assert.equal(removeCalls.get(evt), 1);
        }
    }

    failChatChanged = false;
    detach();
    assert.equal(eventSource.listenerCount(SAMPLE_EVENT_TYPES.CHAT_CHANGED), 0);
    assert.equal(removeCalls.get(SAMPLE_EVENT_TYPES.CHAT_CHANGED), 2);
    for (const evt of events) {
        if (evt !== SAMPLE_EVENT_TYPES.CHAT_CHANGED) {
            assert.equal(removeCalls.get(evt), 1, `${evt} must not be detached twice`);
        }
    }
});

async function loadRealBootstrapScenario({
    delegated = false,
    failUnsub = false,
    failRuntimeDispose = false,
    autoEmitAppReady = true,
    useInstallDirectly = false,
} = {}) {
    const noop = () => {};
    const eventSource = createMockEventSource();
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

    /** @type {Map<string, Array<() => void>>} */
    const windowListeners = new Map();
    /** @type {Record<string, any>} */
    const windowMock = {
        location: { origin: 'http://localhost', search: '' },
        fetch: async () => ({}),
        addEventListener(evt, fn) {
            const list = windowListeners.get(evt) ?? [];
            list.push(fn);
            windowListeners.set(evt, list);
        },
    };
    const dispatchWindowEvent = (evt) => {
        for (const fn of (windowListeners.get(evt) ?? []).slice()) {
            fn();
        }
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
        '../../scripts/util/host-identity.js': { hostPlatform: () => 'macos', isDesktopHost: () => false, isMobileHost: () => false },
        './kernel/tracing/trace.js': { createTraceIdFactory: () => () => 'trace-1', DEFAULT_TRACE_HEADER: 'x-trace-id' },
        './api/tavern-helper.js': { installTavernHelperApi: (api) => { api.tavernHelper = mockBridge; } },
        './bootstrap/initialize-tauri-integration.js': { initializeTauriIntegration: async () => {} },
        './services/dom-observer/document-observer-hub.js': { subscribeDocumentObserver: () => noop },
        './services/tavern-helper/scoped-script-runtime.js': { createScopedScriptRuntime: () => mockRuntime },
        './services/tavern-helper/scoped-script-utils.js': { buildScopedRuntimeContextAndFallback: () => ({ ctx: {}, fallback: {} }) },
        './services/tavern-helper/host-runtime-gate.js': {
            attachForwardedTavernEvents,
            createTavernHelperHostRuntimeController: options => createTavernHelperHostRuntimeController({
                ...options,
                resolveGateState: () => resolveScopedScriptRuntimeGateState({
                    loadExtensions: async () => ({
                        extensionNames: ['third-party/JS-Slash-Runner'],
                        extension_settings: { disabledExtensions: [] },
                        isOfflineExtensionsDiscoveryReady: () => true,
                        isScopedScriptRuntimeDelegatedToThirdParty: () => delegated,
                    }),
                }),
            }),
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

    let handle = null;
    const hostAbi = { services: {} };
    if (useInstallDirectly) {
        windowMock.__TAURITAVERN__ = hostAbi;
        handle = exportsObj.installTavernHelperHostRuntime(hostAbi, { tavernHelper: mockBridge });
    } else {
        exportsObj.bootstrapTauriMain();
    }

    if (autoEmitAppReady) {
        eventSource.emit(SAMPLE_EVENT_TYPES.APP_READY);
        await new Promise((r) => setTimeout(r, 15));
    }

    return {
        eventSource,
        windowMock,
        dispatchWindowEvent,
        hostAbi,
        handle,
        createdElements,
        mockRuntime,
        cleanupOrder,
        unsubError,
        runtimeError,
        setDelegated: value => { delegated = value; },
        setFailFlags: ({ unsub, runtime }) => {
            if (typeof unsub === 'boolean') shouldFailUnsub = unsub;
            if (typeof runtime === 'boolean') shouldFailRuntime = runtime;
        },
        getCounts: () => ({ unsubAttempts, runtimeDisposeAttempts, actionBarUnmountAttempts }),
    };
}

test('JS-Slash-Runner owns startup and activation waits for native runtime and action bar teardown', async () => {
    const scenario = await loadRealBootstrapScenario({ delegated: true, useInstallDirectly: true });
    try {
        assert.equal(scenario.createdElements.size, 0);
        scenario.setDelegated(false);
        await awaitScopedScriptRuntimeReconcile();
        assert.equal(scenario.handle.isMounted(), true);
        assert.equal(scenario.hostAbi.services.scopedScriptRuntime, scenario.mockRuntime);
        scenario.setDelegated(true);
        await awaitScopedScriptRuntimeReconcile();
        assert.equal(scenario.handle.isMounted(), false);
        assert.equal(scenario.getCounts().actionBarUnmountAttempts, 1);
        assert.equal(scenario.createdElements.get('tt-script-action-bar-root').removed, true);
        assert.equal(scenario.hostAbi.services.scopedScriptRuntime, null);
        scenario.setDelegated(false);
        await awaitScopedScriptRuntimeReconcile();
        assert.equal(scenario.handle.isMounted(), true);
    } finally { scenario.handle.dispose(); }
});

test('a failed handover blocks extension activation and retries teardown before native recovery', async () => {
    const scenario = await loadRealBootstrapScenario({ useInstallDirectly: true, failRuntimeDispose: true });
    try {
        scenario.setDelegated(true);
        await assert.rejects(awaitScopedScriptRuntimeReconcile(), err => err === scenario.runtimeError);
        scenario.setFailFlags({ runtime: false });
        scenario.setDelegated(false);
        await awaitScopedScriptRuntimeReconcile();
        assert.equal(scenario.getCounts().runtimeDisposeAttempts, 2);
        assert.equal(scenario.hostAbi.services.scopedScriptRuntime, scenario.mockRuntime);
    } finally { scenario.handle.dispose(); }
});

test('bootstrap.js mounts native TavernHelper runtime directly on APP_READY and disposes cleanly on beforeunload', async () => {
    // Part 1: Normal startup mounts on APP_READY (not before) and tears down on beforeunload
    {
        const scenario = await loadRealBootstrapScenario({ autoEmitAppReady: false });
        assert.equal(scenario.windowMock.__tauritavernScopedScriptRuntime, undefined, 'must not mount before APP_READY');

        scenario.eventSource.emit(SAMPLE_EVENT_TYPES.APP_READY);
        await new Promise((r) => setTimeout(r, 15));

        assert.equal(scenario.windowMock.__tauritavernScopedScriptRuntime, scenario.mockRuntime);
        assert.equal(scenario.windowMock.__TAURITAVERN__.services.scopedScriptRuntime, scenario.mockRuntime);
        assert.ok(scenario.eventSource.listenerCount(SAMPLE_EVENT_TYPES.MESSAGE_RECEIVED) >= 2);
        assert.equal(scenario.createdElements.get('tt-scoped-script-host')?.removed, false);

        scenario.dispatchWindowEvent('beforeunload');
        assert.equal(scenario.getCounts().unsubAttempts, 1);
        assert.equal(scenario.getCounts().runtimeDisposeAttempts, 1);
        assert.equal(scenario.getCounts().actionBarUnmountAttempts, 1);
        assert.equal(scenario.createdElements.get('tt-script-action-bar-root')?.removed, true);
        assert.equal(scenario.createdElements.get('tt-scoped-script-host')?.removed, true);
        assert.equal(scenario.windowMock.__tauritavernScopedScriptRuntime, undefined);
        assert.equal(scenario.windowMock.__TAURITAVERN__.services.scopedScriptRuntime, null);
        assert.equal(scenario.eventSource.listenerCount(SAMPLE_EVENT_TYPES.MESSAGE_RECEIVED), 0);
        assert.equal(scenario.eventSource.listenerCount(SAMPLE_EVENT_TYPES.CHAT_CHANGED), 0);
    }

    // Part 2: beforeunload before APP_READY cancels mount and prevents late mounting
    {
        const scenario = await loadRealBootstrapScenario({ autoEmitAppReady: false });
        scenario.dispatchWindowEvent('beforeunload');
        scenario.eventSource.emit(SAMPLE_EVENT_TYPES.APP_READY);
        await new Promise((r) => setTimeout(r, 15));

        assert.equal(scenario.windowMock.__tauritavernScopedScriptRuntime, undefined);
        assert.equal(scenario.createdElements.size, 0);
    }
});

test('bootstrap.js installTavernHelperHostRuntime isolates failing cleanup steps with retryable doneSteps and AggregateError', async () => {
    // Part 1: Single failure (unsubScopeChanged throws) still runs runtime.dispose + actionBar.unmount + DOM + global cleanup, and retries only failed step
    {
        const scenario = await loadRealBootstrapScenario({
            failUnsub: true,
            failRuntimeDispose: false,
            useInstallDirectly: true,
        });
        assert.equal(scenario.handle.isMounted(), true);
        assert.equal(scenario.windowMock.__tauritavernScopedScriptRuntime, scenario.mockRuntime);

        assert.throws(() => scenario.handle.dispose(), (err) => err === scenario.unsubError);
        assert.equal(scenario.handle.isMounted(), true, 'failed teardown must keep mount retryable');
        assert.equal(scenario.getCounts().unsubAttempts, 1);
        assert.equal(scenario.getCounts().runtimeDisposeAttempts, 1, 'runtime.dispose() MUST run even after unsubScopeChanged() throws');
        assert.equal(scenario.getCounts().actionBarUnmountAttempts, 1, 'actionBar.unmount() MUST run even after unsubScopeChanged() throws');
        assert.equal(scenario.createdElements.get('tt-script-action-bar-root')?.removed, true);
        assert.equal(scenario.createdElements.get('tt-scoped-script-host')?.removed, true);
        assert.equal(scenario.windowMock.__tauritavernScopedScriptRuntime, undefined);
        assert.equal(scenario.hostAbi.services.scopedScriptRuntime, null);
        assert.equal(scenario.eventSource.listenerCount(SAMPLE_EVENT_TYPES.MESSAGE_RECEIVED), 0);
        assert.equal(scenario.eventSource.listenerCount(SAMPLE_EVENT_TYPES.CHAT_CHANGED), 0);
        assert.ok(
            scenario.cleanupOrder.indexOf('unsubScopeChanged') < scenario.cleanupOrder.indexOf('runtime.dispose'),
            'runtime.dispose() runs after unsubScopeChanged() without being skipped',
        );

        // Second attempt still fails on unsubScopeChanged without repeating already-succeeded steps
        assert.throws(() => scenario.handle.dispose(), (err) => err === scenario.unsubError);
        assert.equal(scenario.getCounts().unsubAttempts, 2, 'failed step MUST be retried on subsequent teardown attempt');
        assert.equal(scenario.getCounts().runtimeDisposeAttempts, 1, 'already-succeeded cleanup step is not duplicated');
        assert.equal(scenario.getCounts().actionBarUnmountAttempts, 1, 'already-succeeded unmount is not duplicated');

        // Third attempt recovers cleanly
        scenario.setFailFlags({ unsub: false });
        scenario.handle.dispose();
        assert.equal(scenario.handle.isMounted(), false);
        assert.equal(scenario.getCounts().unsubAttempts, 3);
        assert.equal(scenario.getCounts().runtimeDisposeAttempts, 1);

        // Extra dispose() after success is an idempotent no-op
        scenario.handle.dispose();
        assert.equal(scenario.getCounts().unsubAttempts, 3);
    }

    // Part 2: Multiple failures throw AggregateError containing all collected errors after attempting every remaining step
    {
        const scenario = await loadRealBootstrapScenario({
            failUnsub: true,
            failRuntimeDispose: true,
            useInstallDirectly: true,
        });
        assert.throws(
            () => scenario.handle.dispose(),
            (err) => err instanceof AggregateError
                && err.errors.length === 2
                && err.errors[0] === scenario.unsubError
                && err.errors[1] === scenario.runtimeError,
        );
        assert.equal(scenario.getCounts().runtimeDisposeAttempts, 1);
        assert.equal(scenario.getCounts().actionBarUnmountAttempts, 1, 'actionBar.unmount() MUST still run even when both unsubScopeChanged and runtime.dispose throw');
        assert.equal(scenario.createdElements.get('tt-scoped-script-host')?.removed, true);
        assert.equal(scenario.windowMock.__tauritavernScopedScriptRuntime, undefined);

        scenario.setFailFlags({ unsub: false, runtime: false });
        scenario.handle.dispose();
        assert.equal(scenario.handle.isMounted(), false);
        assert.equal(scenario.getCounts().unsubAttempts, 2);
        assert.equal(scenario.getCounts().runtimeDisposeAttempts, 2);
        assert.equal(scenario.getCounts().actionBarUnmountAttempts, 1);
    }
});

test('P1-R4-01: real createScopedScriptRuntime() isolates failing handles across scopes, retries failed handles cleanly, and avoids duplicate disposal', async () => {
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

    const liveRuntime = createScopedScriptRuntime({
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

    try {
        await liveRuntime.syncContext({ stableChatId: 'chat-r4', characterId: 'Alice', presetName: 'PresetA' });
        assert.equal(mountSandboxCalls, 4, 'all 4 approved scripts across 3 scopes must be mounted');

        // Attempt #1 & #2: unsubScope, preset-flaky, char-flaky all fail; succeeded handles MUST only run ONCE!
        teardownStarted = true;
        assert.throws(
            () => liveRuntime.dispose(),
            (err) => err instanceof AggregateError
                && err.errors.length === 3
                && err.errors.includes(unsubError)
                && err.errors.includes(charError)
                && err.errors.includes(presetError),
        );
        assert.throws(
            () => liveRuntime.dispose(),
            (err) => err instanceof AggregateError
                && err.errors.length === 3
                && err.errors.includes(unsubError)
                && err.errors.includes(charError)
                && err.errors.includes(presetError),
        );
        assert.equal(unsubScopeCalls, 2);
        assert.deepEqual(
            disposeCalls,
            { 'global-ok': 1, 'preset-flaky': 2, 'char-ok': 1, 'char-flaky': 2 },
            'succeeded handles (global-ok, char-ok) MUST run strictly once even across retries',
        );

        // Verify runtime already stopped accepting new work immediately after attempt #1 began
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

        // Attempt #3: unsubScope & preset-flaky recover, char-flaky STILL fails -> MUST NOT return false success!
        failUnsub = false;
        failPreset = false;
        assert.throws(
            () => liveRuntime.dispose(),
            (err) => err === charError,
        );
        assert.equal(unsubScopeCalls, 3, 'failed unsubScope retried and succeeded on attempt #3');
        assert.deepEqual(
            disposeCalls,
            { 'global-ok': 1, 'preset-flaky': 3, 'char-ok': 1, 'char-flaky': 3 },
            'already-disposed handles (global-ok, char-ok) MUST NOT be disposed again; failed handles MUST be retried',
        );

        // Attempt #4: char-flaky recovers -> remaining resource cleaned!
        failChar = false;
        liveRuntime.dispose();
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
        liveRuntime.dispose();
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

    /** @type {ReturnType<typeof createScopedScriptRuntime> | null} */
    let liveRuntime = null;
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

        liveRuntime = createScopedScriptRuntime({
            container: /** @type {any} */ ({ append() {}, prepend() {} }),
            bridge: /** @type {any} */ (bridge),
            subscribeScopeChanges: false,
            mountSandbox: (opts) => mountTavernHelperSandbox({ ...opts, reportError: () => {} }),
        });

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

        // Attempt #1 & #2: sandbox-ok fully cleans up ONCE; sandbox-flaky fails on unsubBridge + port.close + iframe.remove
        for (let attempt = 0; attempt < 2; attempt++) {
            assert.throws(
                () => liveRuntime.dispose(),
                (err) => err instanceof AggregateError
                    && err.errors.length === 3
                    && err.errors.includes(unsubBridgeError)
                    && err.errors.includes(portCloseError)
                    && err.errors.includes(iframeRemoveError),
            );
        }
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

        // Attempt #3: unsubBridge & port.close recover, iframe.remove STILL fails -> MUST stay retryable!
        failFlakyUnsubBridge = false;
        failFlakyPortClose = false;
        assert.throws(
            () => liveRuntime.dispose(),
            (err) => err === iframeRemoveError,
        );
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

        // Attempt #4: iframe.remove recovers -> teardown completes!
        failFlakyIframeRemove = false;
        liveRuntime.dispose();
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
        liveRuntime?.dispose();
        if (prevDoc === undefined) delete globalThis.document;
        else globalThis.document = prevDoc;
        if (prevWin === undefined) delete globalThis.window;
        else globalThis.window = prevWin;
        if (prevMC === undefined) delete globalThis.MessageChannel;
        else globalThis.MessageChannel = prevMC;
    }
});
