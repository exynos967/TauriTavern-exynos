import { expect, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';
import { createByteCommitHandlers } from '../helpers/ipc-commit-stub.mjs';

const app = await createFrontend();
const { window, startHost, load } = app;
await startHost();
const main = await load('script.js');
await main.getSettings();
const persistence = await load('scripts/tauri/setting/settings-persistence.js');
persistence.captureSettingsSaveState({}, {
    token: 'loaded',
    section_hashes: { appearance: 'a', presets: 'p', layout: 'l', persona_state: 's', core: 'c' },
});
const extensions = await load('scripts/extensions.js');
const { extension_settings } = extensions;
const originalSetTimeout = window.setTimeout;
const reloadNavigation = event => {
    if (event.navigationType === 'reload') event.preventDefault();
};
window.navigation?.addEventListener('navigate', reloadNavigation);
let scheduledDelays;

function captureScheduledDelays() {
    scheduledDelays = [];
    window.setTimeout = (_callback, ms = 0) => {
        scheduledDelays.push(ms);
        return 0;
    };
}

function installSettingsCommit(invoke, onCommit = () => ({
    tauritavern_settings_revision: {
        token: 'saved',
        section_hashes: { appearance: 'a2', presets: 'p2', layout: 'l2', persona_state: 's2', core: 'c2' },
    },
}), onCall = () => {}) {
    const handlers = createByteCommitHandlers('settings', () => onCommit());
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'commit_settings_sections') {
            onCall();
            return onCommit(args?.request);
        }
        if (command === 'begin_chunked_commit' && args?.request?.domain === 'settings') {
            onCall();
            return handlers.begin_chunked_commit(args, options, invoke);
        }
        if (command === 'append_chunked_commit_chunk' && options?.headers?.['commit-domain'] === 'settings') {
            return handlers.append_chunked_commit_chunk(args, options, invoke);
        }
        if (command === 'finish_chunked_commit' && args?.request?.domain === 'settings') {
            return handlers.finish_chunked_commit(args, options, invoke);
        }
        if (command === 'abort_chunked_commit' && args?.request?.domain === 'settings') {
            return handlers.abort_chunked_commit(args, options, invoke);
        }
        return invoke(command, args, options);
    };
}

function resetSettingsBaseline() {
    persistence.captureSettingsSaveState({}, {
        token: `test-${crypto.randomUUID()}`,
        section_hashes: { appearance: 'a', presets: 'p', layout: 'l', persona_state: 's', core: 'c' },
    });
}

test.sequential('uninstall saves settings before deleting opted-in extension storage', async () => {
    resetSettingsBaseline();
    const calls = [];
    const deletedNamespaces = [];
    let fileDeleteCount = 0;
    const invoke = window.__TAURI_INTERNALS__.invoke;
    captureScheduledDelays();
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'delete_extension') { fileDeleteCount += 1; calls.push('files'); return true; }
        if (command === 'delete_extension_store_namespace') {
            calls.push('store');
            deletedNamespaces.push(args?.namespace);
            return true;
        }
        return invoke(command, args, options);
    };
    const passthrough = window.__TAURI_INTERNALS__.invoke;
    installSettingsCommit(passthrough, undefined, () => calls.push('settings'));
    extension_settings.disabledExtensions = ['third-party/sample', 'other'];
    extension_settings.sample = { keep: false };
    try {
        expect(await extensions.deleteExtension('sample', false, { deleteSettingsKey: true, deleteStoreNamespace: true })).toBe(true);
        expect(calls).toEqual(['files', 'settings', 'store']);
        expect(fileDeleteCount).toBe(1);
        expect(deletedNamespaces).toEqual(['sample']);
        expect(extension_settings.disabledExtensions).toEqual(['other']);
        expect(Object.hasOwn(extension_settings, 'sample')).toBe(false);
        expect(scheduledDelays).toContain(1000);
    } finally {
        window.__TAURI_INTERNALS__.invoke = invoke;
        window.setTimeout = originalSetTimeout;
    }
});

test.sequential.each([
    ['settings commit rejection', async () => { throw new Error('settings rejected'); }],
    ['settings commit false', async () => false],
])('%s rolls settings back and leaves the extension namespace intact', async (_label, commitResult) => {
    resetSettingsBaseline();
    captureScheduledDelays();
    const calls = [];
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'delete_extension') { calls.push('files'); return true; }
        if (command === 'delete_extension_store_namespace') { calls.push('store'); return true; }
        return invoke(command, args, options);
    };
    const passthrough = window.__TAURI_INTERNALS__.invoke;
    installSettingsCommit(passthrough, async () => {
        const result = await commitResult();
        if (result instanceof Error) throw result;
        return result;
    }, () => calls.push('settings'));
    const previousDisabled = ['third-party/sample', 'other'];
    const previousSettings = { retained: true };
    extension_settings.disabledExtensions = [...previousDisabled];
    extension_settings.sample = previousSettings;
    const messages = [];
    const originalError = window.toastr.error;
    window.toastr.error = (...args) => messages.push(args);
    try {
        expect(await extensions.deleteExtension('sample', false, { deleteSettingsKey: true, deleteStoreNamespace: true })).toBe(false);
        expect(calls).toEqual(['files', 'settings']);
        expect(extension_settings.disabledExtensions).toEqual(previousDisabled);
        expect(extension_settings.sample).toBe(previousSettings);
        expect(messages.some(args => String(args[0]).includes('files were deleted'))).toBe(true);
        expect(scheduledDelays).toEqual([]);
    } finally {
        window.toastr.error = originalError;
        window.__TAURI_INTERNALS__.invoke = invoke;
        window.setTimeout = originalSetTimeout;
    }
});

test.sequential.each([true, false])('store cleanup failure %s reports partial completion without a scheduled reload', async (throws) => {
    resetSettingsBaseline();
    const calls = [];
    const invoke = window.__TAURI_INTERNALS__.invoke;
    captureScheduledDelays();
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'delete_extension') { calls.push('files'); return true; }
        if (command === 'delete_extension_store_namespace') {
            calls.push('store');
            if (throws) throw new Error('store failed');
            return false;
        }
        return invoke(command, args, options);
    };
    const passthrough = window.__TAURI_INTERNALS__.invoke;
    installSettingsCommit(passthrough, undefined, () => calls.push('settings'));
    extension_settings.disabledExtensions = ['third-party/sample'];
    extension_settings.sample = { retained: false };
    const messages = [];
    const originalError = window.toastr.error;
    window.toastr.error = (...args) => messages.push(args);
    try {
        expect(await extensions.deleteExtension('sample', false, { deleteSettingsKey: true, deleteStoreNamespace: true })).toBe(false);
        expect(calls).toEqual(['files', 'settings', 'store']);
        expect(messages.some(args => String(args[0]).includes('could not be deleted'))).toBe(true);
        expect(scheduledDelays).toEqual([]);
    } finally {
        window.toastr.error = originalError;
        window.__TAURI_INTERNALS__.invoke = invoke;
        window.setTimeout = originalSetTimeout;
    }
});

test.sequential.each(['memory', 'tauritavern.core', 'agent-system'])('protected identity %s protects settings and store data without blocking file uninstall', async (name) => {
    resetSettingsBaseline();
    captureScheduledDelays();
    const calls = [];
    const deletedNamespaces = [];
    let fileDeleteCount = 0;
    const invoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
        if (command === 'delete_extension') { fileDeleteCount += 1; calls.push('files'); return true; }
        if (command === 'delete_extension_store_namespace') { calls.push('store'); deletedNamespaces.push(args?.namespace); }
        return invoke(command, args, options);
    };
    const passthrough = window.__TAURI_INTERNALS__.invoke;
    installSettingsCommit(passthrough, undefined, () => calls.push('settings'));
    const hadMemory = Object.hasOwn(extension_settings, 'memory');
    const previousMemory = extension_settings.memory;
    const previous = { protectedValue: name };
    if (name === 'memory') extension_settings.memory = previous;
    try {
        const deleted = await extensions.deleteExtension(name, false, {
            deleteSettingsKey: name === 'memory',
            deleteStoreNamespace: name !== 'memory',
        });
        expect(calls).toEqual(['files', 'settings']);
        expect(fileDeleteCount).toBe(1);
        expect(deletedNamespaces).toEqual([]);
        expect(deleted).toBe(true);
        if (name === 'memory') expect(extension_settings[name]).toBe(previous);
        expect(scheduledDelays).toContain(1000);
    } finally {
        window.__TAURI_INTERNALS__.invoke = invoke;
        window.setTimeout = originalSetTimeout;
        if (hadMemory) extension_settings.memory = previousMemory;
        else delete extension_settings.memory;
    }
});

test.sequential('delete confirmation renders unchecked cleanup controls only for eligible data', async () => {
    await extensions.ensureExtensionsUiReady();
    const popupModule = await load('scripts/popup.js');
    const originalShow = popupModule.Popup.prototype.show;
    const invoke = window.__TAURI_INTERNALS__.invoke;
    const captured = [];
    const list = [
        { namespace: 'ordinary', totalBytes: 20, jsonEntries: 1, blobEntries: 0 },
        { namespace: 'tauritavern.core', totalBytes: 30, jsonEntries: 1, blobEntries: 0 },
        { namespace: 'agent-system', totalBytes: 40, jsonEntries: 1, blobEntries: 0 },
    ];
    window.__TAURI_INTERNALS__.invoke = async (command, args, options) => (
        command === 'list_extension_store_namespaces' ? list : invoke(command, args, options)
    );
    popupModule.Popup.prototype.show = function (...args) {
        const shown = originalShow.call(this, ...args);
        captured.push(this);
        return shown;
    };
    const root = window.document.createElement('div');
    root.className = 'extensions_info';
    const previousOrdinary = extension_settings.ordinary;
    extension_settings.ordinary = { value: true };
    for (const name of ['ordinary', 'memory', 'tauritavern.core', 'agent-system']) {
        const block = window.document.createElement('div');
        block.className = 'extension_block';
        const button = window.document.createElement('button');
        button.className = 'btn_delete';
        button.dataset.name = name;
        block.append(button);
        root.append(block);
    }
    window.document.body.append(root);
    try {
        for (const button of root.querySelectorAll('.btn_delete')) {
            const before = captured.length;
            button.click();
            while (captured.length === before) await Promise.resolve();
            const popup = captured.at(-1);
            expect(popup.dlg.open).toBe(true);
            const name = button.dataset.name;
            const settingInput = popup.dlg.querySelector('#extension_delete_settings_key');
            const storeInput = popup.dlg.querySelector('#extension_delete_store_namespace');
            if (name === 'ordinary') {
                expect(settingInput?.type).toBe('checkbox');
                expect(settingInput?.checked).toBe(false);
                expect(settingInput?.getClientRects().length).toBeGreaterThan(0);
                expect(storeInput?.type).toBe('checkbox');
                expect(storeInput?.checked).toBe(false);
                expect(storeInput?.getClientRects().length).toBeGreaterThan(0);
            } else if (name === 'memory') {
                expect(settingInput).toBeNull();
            } else {
                expect(storeInput).toBeNull();
            }
            await popup.completeCancelled();
        }
        expect(captured).toHaveLength(4);
    } finally {
        root.remove();
        popupModule.Popup.prototype.show = originalShow;
        window.__TAURI_INTERNALS__.invoke = invoke;
        if (previousOrdinary === undefined) delete extension_settings.ordinary;
        else extension_settings.ordinary = previousOrdinary;
        window.navigation?.removeEventListener('navigate', reloadNavigation);
        app.close();
    }
});

