// @ts-check

import { invoke } from '../../../tauri-bridge.js';
import { LEGACY_RETIRED_EXTENSION_SETTINGS_KEYS } from './settings-persistence.js';

const legacyProtectedKeys = new Set(LEGACY_RETIRED_EXTENSION_SETTINGS_KEYS);
const encoder = new TextEncoder();
const reportKey = 'tauritavern:extension-data-cleanup-report';

/** @param {string} namespace */
export function isProtectedExtensionStoreNamespace(namespace) {
    return !namespace || namespace.startsWith('.') || namespace.startsWith('tauritavern.') ||
        namespace === 'agent-system' || namespace === 'in-app-agent';
}

/** @param {string} key @param {ReadonlySet<string>} builtinKeys */
export function isProtectedExtensionSettingsKey(key, builtinKeys) {
    return !key || builtinKeys.has(key) || legacyProtectedKeys.has(key);
}

/** @param {unknown} value */
export function measureJsonUtf8Bytes(value) {
    try {
        const json = JSON.stringify(value);
        return json === undefined ? 0 : encoder.encode(json).byteLength;
    } catch {
        return 0;
    }
}

/** @param {string} key @param {unknown} value */
export function inspectExtensionSettingsEntry(key, value) {
    const plainObject = value !== null && typeof value === 'object' && !Array.isArray(value) &&
        (Object.getPrototypeOf(value) === Object.prototype || Object.getPrototypeOf(value) === null);
    const isArray = Array.isArray(value);
    return {
        key,
        bytes: measureJsonUtf8Bytes(value),
        itemCount: plainObject ? Object.keys(value).length : (isArray ? value.length : null),
        itemKind: plainObject ? 'keys' : (isArray ? 'items' : null),
    };
}

/** @param {Record<string, unknown>} extensionSettings @param {ReadonlySet<string>} builtinKeys */
export function readExtensionSettingsUsage(extensionSettings, builtinKeys) {
    const entries = Object.entries(extensionSettings)
        .filter(([key]) => !isProtectedExtensionSettingsKey(key, builtinKeys))
        .map(([key, value]) => inspectExtensionSettingsEntry(key, value))
        .sort((a, b) => b.bytes - a.bytes || a.key.localeCompare(b.key));
    return { totalBytes: entries.reduce((sum, entry) => sum + entry.bytes, 0), entries };
}

/** @param {Record<string, unknown>} extensionSettings @param {string} key @param {ReadonlySet<string>} builtinKeys */
export function readMatchingExtensionSettingsEntry(extensionSettings, key, builtinKeys) {
    if (isProtectedExtensionSettingsKey(key, builtinKeys) || !Object.hasOwn(extensionSettings, key)) return null;
    return inspectExtensionSettingsEntry(key, extensionSettings[key]);
}

export async function listExtensionStoreNamespaces() {
    /** @type {Array<{ namespace: string; totalBytes: number; jsonEntries: number; blobEntries: number }>} */
    const namespaces = await invoke('list_extension_store_namespaces');
    const entries = namespaces.filter(entry => !isProtectedExtensionStoreNamespace(entry.namespace))
        .sort((a, b) => b.totalBytes - a.totalBytes || a.namespace.localeCompare(b.namespace));
    return { totalBytes: entries.reduce((sum, entry) => sum + entry.totalBytes, 0), entries };
}

/** @param {string} namespace */
export async function deleteExtensionStoreNamespace(namespace) {
    if (isProtectedExtensionStoreNamespace(namespace)) throw new Error(`Protected extension store namespace: ${namespace}`);
    return invoke('delete_extension_store_namespace', { namespace });
}

/** @param {{ extensionSettingsKeys: string[], extensionStoreNamespaces: string[] }} selection
 * @param {{ extensionSettings: Record<string, unknown>, builtinKeys: ReadonlySet<string>, saveSettings: () => Promise<unknown> }} context */
export async function deleteSelectedExtensionData(selection, { extensionSettings, builtinKeys, saveSettings }) {
    for (const key of selection.extensionSettingsKeys) {
        if (isProtectedExtensionSettingsKey(key, builtinKeys)) throw new Error(`Protected extension settings key: ${key}`);
    }
    for (const namespace of selection.extensionStoreNamespaces) {
        if (isProtectedExtensionStoreNamespace(namespace)) throw new Error(`Protected extension store namespace: ${namespace}`);
    }

    const deletedNamespaces = [];
    const failedNamespaces = [];
    for (const namespace of selection.extensionStoreNamespaces) {
        try {
            if (await deleteExtensionStoreNamespace(namespace)) {
                deletedNamespaces.push(namespace);
            } else {
                failedNamespaces.push({ namespace, message: 'Namespace was not found.' });
            }
        } catch (error) {
            failedNamespaces.push({ namespace, message: error instanceof Error ? error.message : String(error) });
        }
    }

    const removedSettingsKeys = [];
    const originals = new Map();
    let removedSettingsBytes = 0;
    for (const key of selection.extensionSettingsKeys) {
        if (!Object.hasOwn(extensionSettings, key)) continue;
        const value = extensionSettings[key];
        originals.set(key, value);
        removedSettingsBytes += measureJsonUtf8Bytes(value);
        delete extensionSettings[key];
        removedSettingsKeys.push(key);
    }
    if (removedSettingsKeys.length > 0) {
        try {
            const saved = await saveSettings();
            if (saved === false) throw new Error('Settings save was rejected.');
        } catch (error) {
            for (const [key, value] of originals) extensionSettings[key] = value;
            const storeNote = deletedNamespaces.length > 0
                ? ` ${deletedNamespaces.length} extension store namespace(s) were already deleted.`
                : '';
            const reason = error instanceof Error ? error.message : String(error);
            throw new Error(`Could not save extension settings: ${reason}.${storeNote}`);
        }
    }
    return { removedSettingsKeys, removedSettingsBytes, deletedNamespaces, failedNamespaces };
}

/** @param {unknown} report */
export function saveExtensionDataCleanupReport(report) {
    sessionStorage.setItem(reportKey, JSON.stringify(report));
}

export function consumeExtensionDataCleanupReport() {
    const report = sessionStorage.getItem(reportKey);
    sessionStorage.removeItem(reportKey);
    return report === null ? null : JSON.parse(report);
}
