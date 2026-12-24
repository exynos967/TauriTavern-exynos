import assert from 'node:assert/strict';
import test from 'node:test';

import {
    deleteSelectedExtensionData,
    isProtectedExtensionSettingsKey,
    isProtectedExtensionStoreNamespace,
    listExtensionStoreNamespaces,
    readExtensionSettingsUsage,
} from '../src/scripts/tauri/setting/extension-storage.js';

 test('protected settings and store namespaces are hidden and listing is byte sorted', async () => {
    const keys = new Set(['builtin']);
    const settings = readExtensionSettingsUsage({ builtin: { a: 1 }, cfg: [1], alpha: { x: 1 } }, keys);
    assert.deepEqual(settings.entries.map(entry => entry.key), ['alpha']);
    assert.equal(isProtectedExtensionSettingsKey('cfg', keys), true);
    assert.equal(isProtectedExtensionStoreNamespace('.tauritavern'), true);
    assert.equal(isProtectedExtensionStoreNamespace('tauritavern.cache'), true);

    const previous = globalThis.window;
    globalThis.window = { __TAURI_INTERNALS__: { invoke: async () => [
        { namespace: 'agent-system', totalBytes: 99, jsonEntries: 1, blobEntries: 0 },
        { namespace: 'zeta', totalBytes: 2, jsonEntries: 1, blobEntries: 0 },
        { namespace: 'alpha', totalBytes: 3, jsonEntries: 1, blobEntries: 0 },
    ] } };
    try {
        const result = await listExtensionStoreNamespaces();
        assert.deepEqual(result.entries.map(entry => entry.namespace), ['alpha', 'zeta']);
        assert.equal(result.totalBytes, 5);
    } finally {
        if (previous === undefined) delete globalThis.window;
        else globalThis.window = previous;
    }
});

test('deletion rejects protected selections and rolls back settings on save failure', async () => {
    const extensionSettings = { custom: { count: 2 } };
    const context = { extensionSettings, builtinKeys: new Set(), saveSettings: async () => { throw new Error('save failed'); } };
    await assert.rejects(() => deleteSelectedExtensionData({ extensionSettingsKeys: ['cfg'], extensionStoreNamespaces: [] }, context), /Protected/);
    await assert.rejects(() => deleteSelectedExtensionData({ extensionSettingsKeys: [], extensionStoreNamespaces: ['agent-system'] }, context), /Protected/);
    await assert.rejects(() => deleteSelectedExtensionData({ extensionSettingsKeys: ['custom'], extensionStoreNamespaces: [] }, context), /save failed/);
    assert.deepEqual(extensionSettings.custom, { count: 2 });
});

test('deletion rolls back settings when saveSettings returns false', async () => {
    const extensionSettings = { custom: { count: 2 } };
    const context = { extensionSettings, builtinKeys: new Set(), saveSettings: async () => false };
    await assert.rejects(
        () => deleteSelectedExtensionData({ extensionSettingsKeys: ['custom'], extensionStoreNamespaces: [] }, context),
        /Settings save was rejected/,
    );
    assert.deepEqual(extensionSettings.custom, { count: 2 });
});
