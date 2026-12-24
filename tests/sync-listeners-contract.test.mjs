import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';
import test from 'node:test';

import {
    isSyncReloadCommitted,
    isSyncReloadPending,
    markSyncReloadCommitted,
    registerSyncReloadPreparer,
    resetSyncReloadStateForTests,
    setRemoteSyncReloadPending,
} from '../src/scripts/tauri/setting/setting-panel/sync-reload-state.js';

let nextCaseId = 0;
let activeBundleCaseId = 0;

const hooksState = {
    timeline: [],
    bundleImportEntered: null,
    bundleImportGate: null,
    errorPopupCalls: [],
    genericPopupCalls: [],
    stylesheets: [],
    activePopups: [],
};

function resetHooksState() {
    hooksState.timeline.length = 0;
    hooksState.bundleImportEntered = null;
    hooksState.bundleImportGate = null;
    hooksState.errorPopupCalls.length = 0;
    hooksState.genericPopupCalls.length = 0;
    hooksState.stylesheets.length = 0;
    hooksState.activePopups.length = 0;
}

const HOOKS_GLOBAL_KEY = '__TT_SYNC_LISTENERS_CONTRACT_STATE__';
globalThis[HOOKS_GLOBAL_KEY] = hooksState;

const moduleHook = registerHooks({
    resolve(specifier, context, nextResolve) {
        if (context.parentURL?.includes('/src/scripts/tauri/setting/setting-panel/sync-listeners.js')) {
            if (specifier === '../panel-popup.js') {
                return { url: 'tt-sync-listeners-test:panel-popup.js', shortCircuit: true };
            }
            if (specifier === '../../../popup.js') {
                return { url: 'tt-sync-listeners-test:popup.js', shortCircuit: true };
            }
            if (specifier === './popup-utils.js') {
                return { url: 'tt-sync-listeners-test:popup-utils.js', shortCircuit: true };
            }
            if (specifier.includes('/dist/sync.bundle.js')) {
                return { url: `tt-sync-listeners-test:sync-bundle-${activeBundleCaseId}.js`, shortCircuit: true };
            }
        }
        return nextResolve(specifier, context);
    },
    load(url, context, nextLoad) {
        if (url === 'tt-sync-listeners-test:panel-popup.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    const state = globalThis.${HOOKS_GLOBAL_KEY};
                    export function ensureStylesheet(id, href) {
                        state.stylesheets.push({ id, href });
                    }
                `,
            };
        }
        if (url === 'tt-sync-listeners-test:popup.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    const state = globalThis.${HOOKS_GLOBAL_KEY};
                    export const POPUP_TYPE = { DISPLAY: 'display', TEXT: 'text' };
                    export class Popup {
                        constructor(content, type, inputValue, options) {
                            this.content = content;
                            this.type = type;
                            this.options = options;
                            this._done = Promise.withResolvers();
                            state.activePopups.push(this);
                        }
                        show() {
                            state.timeline.push('popup:show');
                            return this._done.promise;
                        }
                        async completeAffirmative() {
                            state.timeline.push('popup:completeAffirmative');
                            this._done.resolve(1);
                        }
                    }
                    export async function callGenericPopup(message, type, input, options) {
                        state.timeline.push('terminal:generic-popup');
                        state.genericPopupCalls.push({ message, type, input, options });
                    }
                `,
            };
        }
        if (url === 'tt-sync-listeners-test:popup-utils.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    const state = globalThis.${HOOKS_GLOBAL_KEY};
                    export async function showErrorPopup(message) {
                        state.timeline.push('terminal:error-popup');
                        state.errorPopupCalls.push(message);
                    }
                `,
            };
        }
        if (url.startsWith('tt-sync-listeners-test:sync-bundle-')) {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    const state = globalThis.${HOOKS_GLOBAL_KEY};
                    state.timeline.push('bundle:import-start');
                    state.bundleImportEntered?.resolve();
                    if (state.bundleImportGate) {
                        await state.bundleImportGate.promise;
                    }
                    state.timeline.push('bundle:import-resolved');
                    export function mountTauriTavernSyncProgressApp(mount, initialState) {
                        state.timeline.push('progress:mount');
                        return {
                            update(nextState) {
                                state.timeline.push(\`progress:update:\${nextState?.payload?.phase ?? ''}\`);
                            },
                            unmount() {
                                state.timeline.push('progress:unmount');
                            },
                        };
                    }
                `,
            };
        }
        return nextLoad(url, context);
    },
});

test.after(() => {
    moduleHook.deregister();
    delete globalThis[HOOKS_GLOBAL_KEY];
});

function overrideGlobal(t, name, value) {
    const previous = Object.getOwnPropertyDescriptor(globalThis, name);
    Object.defineProperty(globalThis, name, {
        configurable: true,
        writable: true,
        value,
    });
    t.after(() => {
        if (previous) {
            Object.defineProperty(globalThis, name, previous);
        } else {
            delete globalThis[name];
        }
    });
}

async function flushMicrotasks(rounds = 8) {
    for (let i = 0; i < rounds; i += 1) {
        await Promise.resolve();
    }
}

async function setupSyncListenersEnv(t) {
    resetSyncReloadStateForTests();
    resetHooksState();
    t.after(() => {
        resetSyncReloadStateForTests();
        resetHooksState();
    });

    const dispatchedEvents = [];
    const reloadCalls = [];
    const tauriListeners = new Map();
    const callbacks = new Map();
    let nextCbId = 1;

    const fakeWindow = {
        addEventListener() {},
        removeEventListener() {},
        dispatchEvent(event) {
            dispatchedEvents.push(event.type);
            return true;
        },
        location: {
            reload() {
                reloadCalls.push('reload');
            },
        },
        __TAURI_INTERNALS__: {
            transformCallback(fn) {
                const id = nextCbId++;
                callbacks.set(id, fn);
                return id;
            },
            async invoke(command, args) {
                if (command === 'plugin:event|listen') {
                    tauriListeners.set(args.event, callbacks.get(args.handler));
                    return args.handler;
                }
                if (command === 'plugin:event|unlisten') {
                    tauriListeners.delete(args.event);
                    return null;
                }
                throw new Error(`Unexpected invoke: ${command}`);
            },
        },
    };

    overrideGlobal(t, 'window', fakeWindow);
    overrideGlobal(t, 'document', {
        createElement(tag) {
            return { tagName: String(tag).toUpperCase() };
        },
    });
    overrideGlobal(t, 'localStorage', {
        getItem: () => null,
        setItem() {},
        removeItem() {},
    });
    overrideGlobal(t, 'navigator', { language: 'en' });

    nextCaseId += 1;
    activeBundleCaseId = nextCaseId;
    const mod = await import(`../src/scripts/tauri/setting/setting-panel/sync-listeners.js?case=${nextCaseId}`);
    return {
        mod,
        dispatchedEvents,
        reloadCalls,
        emitTauriEvent: (name, payload) => tauriListeners.get(name)?.({ payload }),
    };
}

test('sync-listeners clears remote pending state on remote_request_accepted and Push completion even when popup work fails', async (t) => {
    const { mod, reloadCalls } = await setupSyncListenersEnv(t);
    const { showSyncReportResult, showTtSyncCompleted } = mod;

    // remote_request_accepted clears uncommitted pending remote pull state without committing reload.
    setRemoteSyncReloadPending(true);
    assert.equal(isSyncReloadPending(), true);
    await showSyncReportResult({
        job: {
            origin: { type: 'remote_request' },
            endpoint: { type: 'lan_peer' },
        },
        result: { status: 'remote_request_accepted' },
    });
    assert.equal(isSyncReloadPending(), false);
    assert.equal(isSyncReloadCommitted(), false);
    assert.deepEqual(reloadCalls, []);

    // Remote Push completion resets remoteSyncReloadPending without reloading.
    setRemoteSyncReloadPending(true);
    await showSyncReportResult({
        job: {
            origin: { type: 'remote_request' },
            endpoint: { type: 'remote_server' },
            intent: 'replicate_local_to_remote',
        },
        result: {
            status: 'completed',
            summary: { files_total: 4, bytes_total: 1024, files_deleted: 0 },
        },
    }, {
        closeProgress: async () => {},
        showTtCompleted: (payload, opts) => showTtSyncCompleted(payload, {
            ...opts,
            closeProgress: async () => {},
            loadPopup: async () => ({
                callGenericPopup: async () => {},
                POPUP_TYPE: { TEXT: 'text' },
            }),
            prepareReload: () => reloadCalls.push('unexpected-reload'),
        }),
    });
    assert.equal(isSyncReloadPending(), false);
    assert.equal(isSyncReloadCommitted(), false);
    assert.deepEqual(reloadCalls, []);

    // Remote Push completion still clears remoteSyncReloadPending in finally even when UI popup throws.
    setRemoteSyncReloadPending(true);
    await assert.rejects(
        showSyncReportResult({
            job: {
                origin: { type: 'remote_request' },
                endpoint: { type: 'remote_server' },
                intent: 'replicate_local_to_remote',
            },
            result: {
                status: 'completed',
                summary: { files_total: 1, bytes_total: 64, files_deleted: 0 },
            },
        }, {
            showTtCompleted: (payload, opts) => showTtSyncCompleted(payload, {
                ...opts,
                closeProgress: async () => { throw new Error('popup close failed'); },
            }),
        }),
        /popup close failed/,
    );
    assert.equal(isSyncReloadPending(), false);
    assert.equal(isSyncReloadCommitted(), false);
});

test('committed reload state is not cleared by a later non-mutating remote report', async (t) => {
    const { mod } = await setupSyncListenersEnv(t);

    markSyncReloadCommitted();
    assert.equal(isSyncReloadPending(), true);
    assert.equal(isSyncReloadCommitted(), true);
    await mod.showSyncReportResult({
        job: {
            origin: { type: 'remote_request' },
            endpoint: { type: 'lan_peer' },
        },
        result: { status: 'remote_request_accepted' },
    });
    assert.equal(isSyncReloadCommitted(), true);
    assert.equal(isSyncReloadPending(), true);
});

test('sync-listeners reloads for summary-less LAN, remote-request, and TT Pull completions', async (t) => {
    const { mod } = await setupSyncListenersEnv(t);
    const reloads = [];
    const popup = async () => ({
        callGenericPopup: async () => {},
        POPUP_TYPE: { TEXT: 'text' },
    });

    await mod.showSyncReportResult({
        job: { endpoint: { type: 'lan_peer' } },
        result: { status: 'completed' },
    }, {
        showLanCompleted: payload => mod.showLanSyncCompleted(payload, {
            loadPopup: popup,
            prepareReload: () => reloads.push('lan-peer'),
        }),
    });
    assert.deepEqual(reloads, ['lan-peer']);

    resetSyncReloadStateForTests();
    await mod.showSyncReportResult({
        job: {
            origin: { type: 'remote_request' },
            endpoint: { type: 'remote_server' },
        },
        result: { status: 'completed' },
    }, {
        showLanCompleted: payload => mod.showLanSyncCompleted(payload, {
            loadPopup: popup,
            prepareReload: () => reloads.push('remote-request'),
        }),
    });
    assert.deepEqual(reloads, ['lan-peer', 'remote-request']);
    assert.equal(isSyncReloadPending(), true, 'remote-request terminal completion commits its reload');

    resetSyncReloadStateForTests();
    await mod.showSyncReportResult({
        job: { endpoint: { type: 'remote_server' }, intent: 'replicate_remote_to_local' },
        result: { status: 'completed' },
    }, {
        showTtCompleted: (payload, options) => mod.showTtSyncCompleted(payload, {
            ...options,
            loadPopup: popup,
            prepareReload: () => reloads.push('tt-pull'),
        }),
    });
    assert.deepEqual(reloads, ['lan-peer', 'remote-request', 'tt-pull']);
    assert.equal(isSyncReloadPending(), true);
});

test('sync-listeners always prepares reload when completion UI or error-popup import throws', async (t) => {
    const { mod, reloadCalls } = await setupSyncListenersEnv(t);
    const unregister = registerSyncReloadPreparer(() => reloadCalls.push('prepare'));
    t.after(unregister);

    const throwingLan = payload => mod.showLanSyncCompleted(payload, {
        closeProgress: async () => { throw new Error('lan popup failed'); },
    });
    await assert.rejects(mod.showSyncReportResult({
        job: { endpoint: { type: 'lan_peer' } },
        result: { status: 'completed', summary: { files_total: 1, bytes_total: 2 } },
    }, { showLanCompleted: throwingLan }), /lan popup failed/);
    assert.deepEqual(reloadCalls, ['prepare', 'reload']);

    resetSyncReloadStateForTests();
    reloadCalls.length = 0;
    registerSyncReloadPreparer(() => reloadCalls.push('prepare'));
    const throwingTt = payload => mod.showTtSyncCompleted(payload, {
        closeProgress: async () => { throw new Error('tt popup failed'); },
    });
    await assert.rejects(mod.showSyncReportResult({
        job: { endpoint: { type: 'remote_server' }, intent: 'replicate_remote_to_local' },
        result: { status: 'completed', summary: { files_total: 1, bytes_total: 2 } },
    }, { showTtCompleted: throwingTt }), /tt popup failed/);
    assert.deepEqual(reloadCalls, ['prepare', 'reload']);

    resetSyncReloadStateForTests();
    reloadCalls.length = 0;
    registerSyncReloadPreparer(() => reloadCalls.push('prepare'));
    await assert.rejects(mod.showSyncReportResult({
        job: { endpoint: { type: 'lan_peer' } },
        result: { status: 'failed', failure_kind: 'after_partial_local_mutation' },
    }, {
        loadErrorPopup: async () => { throw new Error('error popup import failed'); },
    }), /error popup import failed/);
    assert.deepEqual(reloadCalls, ['prepare', 'reload']);
});

test('sync-listeners end-to-end sync:job progress sets pending reload and closing progress modal awaits in-flight dynamic import', async (t) => {
    const { mod, emitTauriEvent } = await setupSyncListenersEnv(t);
    const importEntered = Promise.withResolvers();
    const importGate = Promise.withResolvers();
    hooksState.bundleImportEntered = importEntered;
    hooksState.bundleImportGate = importGate;

    await mod.installSyncListeners(Promise.resolve());

    // 1. Progress event from remote_request arms remoteSyncReloadPending and starts dynamic import of sync.bundle.js.
    await emitTauriEvent('sync:job', {
        status: 'progress',
        job: {
            origin: { type: 'remote_request' },
            endpoint: { type: 'remote_server' },
            intent: 'replicate_local_to_remote',
        },
        progress: {
            phase: 'Uploading',
            files_done: 1,
            files_total: 2,
            bytes_done: 50,
            bytes_total: 100,
            current_path: 'chats/a.jsonl',
        },
    });
    await importEntered.promise;

    assert.equal(isSyncReloadPending(), true);
    assert.deepEqual(hooksState.timeline, ['bundle:import-start']);

    // 2. Terminal failed event (no local mutation) arrives while sync.bundle.js import is still in flight.
    const terminalPromise = emitTauriEvent('sync:job', {
        status: 'failed',
        job: {
            origin: { type: 'remote_request' },
            endpoint: { type: 'remote_server' },
        },
        result: {
            status: 'failed',
            failure_kind: 'without_local_mutation',
            message: 'Transfer cancelled',
        },
    });
    await flushMicrotasks();

    // Closing the progress modal MUST await the in-flight dynamic import before showing the error dialog.
    assert.equal(isSyncReloadPending(), false);
    assert.deepEqual(hooksState.errorPopupCalls, []);
    assert.deepEqual(hooksState.timeline, ['bundle:import-start']);

    // 3. Once the dynamic import resolves, the modal mounts, shows, closes cleanly, unmounts, and THEN the error popup opens.
    importGate.resolve();
    await terminalPromise;
    await flushMicrotasks();

    assert.deepEqual(hooksState.timeline, [
        'bundle:import-start',
        'bundle:import-resolved',
        'progress:mount',
        'popup:show',
        'popup:completeAffirmative',
        'progress:unmount',
        'terminal:error-popup',
    ]);
    assert.deepEqual(hooksState.errorPopupCalls, ['Transfer cancelled']);
});
