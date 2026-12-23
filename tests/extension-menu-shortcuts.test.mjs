import assert from 'node:assert/strict';
import { test } from 'node:test';

import {
    getExtensionMenuShortcutIds,
    setExtensionMenuShortcutIds,
} from '../src/scripts/tauri/setting/extension-menu-shortcuts.js';

const STORAGE_KEY = 'tauritavern:extensions_menu_shortcuts';

function withMockLocalStorage(run) {
    const values = new Map();
    const originalStorage = Object.getOwnPropertyDescriptor(globalThis, 'localStorage');
    Object.defineProperty(globalThis, 'localStorage', {
        configurable: true,
        value: {
            getItem: key => values.get(key) ?? null,
            setItem: (key, value) => values.set(key, String(value)),
        },
    });
    try {
        return run(values);
    } finally {
        if (originalStorage) {
            Object.defineProperty(globalThis, 'localStorage', originalStorage);
        } else {
            delete globalThis.localStorage;
        }
    }
}

test('quick access selection defaults to Sync and the request inspector, and preserves an explicit empty selection', () => {
    withMockLocalStorage(() => {
        assert.deepEqual(getExtensionMenuShortcutIds(), ['sync', 'llm-api-logs']);

        setExtensionMenuShortcutIds(['frontend-logs', 'sync']);
        assert.deepEqual(getExtensionMenuShortcutIds(), ['sync', 'frontend-logs']);

        setExtensionMenuShortcutIds([]);
        assert.deepEqual(getExtensionMenuShortcutIds(), []);

        assert.throws(() => setExtensionMenuShortcutIds(['unknown']), /unsupported shortcut: unknown/);
    });
});

test('legacy retired script-manager shortcut in localStorage is filtered out while unknown IDs still throw', () => {
    withMockLocalStorage((values) => {
        values.set(STORAGE_KEY, JSON.stringify(['sync', 'script-manager', 'frontend-logs']));
        assert.deepEqual(getExtensionMenuShortcutIds(), ['sync', 'frontend-logs']);

        values.set(STORAGE_KEY, JSON.stringify(['script-manager']));
        assert.deepEqual(getExtensionMenuShortcutIds(), []);

        values.set(STORAGE_KEY, JSON.stringify(['sync', 'unknown']));
        assert.throws(() => getExtensionMenuShortcutIds(), /unsupported shortcut: unknown/);
    });
});
