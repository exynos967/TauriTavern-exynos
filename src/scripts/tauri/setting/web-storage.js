import { callGenericPopup, POPUP_RESULT, POPUP_TYPE } from '../../popup.js';
import { translate } from '../../i18n.js';
import {
    isLocalStorageNearlyFull,
    listIndexedDbNames,
    readLocalStorageUsage,
    scheduleWebStorageCleanup,
} from '../../../tauri/main/services/web-storage/web-storage.js';
import { formatBytes } from './format-bytes.js';
import { createCopyTextAction, ensureStylesheet, showMountedPanelPopup } from './panel-popup.js';
import { runOrPopup } from './setting-panel/popup-utils.js';
import { onDrawerHydrated } from '../../../tauri/main/services/drawer-runtime/drawer-hydrator.js';
import { extension_settings, BUILTIN_EXTENSION_SETTINGS_KEYS } from '../../extensions.js';
import { saveSettings } from '../../../script.js';
import { suppressLifecycleFlushForReload } from '../../../tauri/main/services/lifecycle/lifecycle-flush-service.js';
import {
    consumeExtensionDataCleanupReport,
    deleteSelectedExtensionData,
    listExtensionStoreNamespaces,
    readExtensionSettingsUsage,
    saveExtensionDataCleanupReport,
} from './extension-storage.js';

const WEB_STORAGE_STYLE_ID = 'tauritavern-web-storage-style';

/** @param {{ localStorageKeys: string[], databases: string[] }} selection */
async function confirmCleanup(selection) {
    const count = selection.localStorageKeys.length + selection.databases.length;
    const content = document.createElement('div');
    content.className = 'flex-container flexFlowColumn';
    const title = document.createElement('b');
    title.textContent = translate('Delete {count} selected items?').replace('{count}', String(count));
    const explanation = document.createElement('div');
    explanation.textContent = translate(
        'This cannot be undone. Extensions or character cards that use this data may lose settings, records or caches. The app will then reload.',
    );
    content.append(title, explanation);

    const result = await callGenericPopup(content, POPUP_TYPE.CONFIRM, '', {
        okButton: translate('Delete and Reload'),
        cancelButton: translate('Cancel'),
        wide: false,
        large: false,
    });
    if (result === POPUP_RESULT.AFFIRMATIVE) {
        scheduleWebStorageCleanup(selection);
        suppressLifecycleFlushForReload();
        window.location.reload();
    }
}

export async function openWebStorageManager() {
    return openStorageManager();
}

export async function openExtensionDataManager() {
    return openStorageManager({ initialTab: 'extension-data' });
}

export async function openStorageManager({ initialTab = 'web-storage' } = {}) {
    ensureStylesheet(WEB_STORAGE_STYLE_ID, new URL('./web-storage-app.css', import.meta.url).href);
    const [bundle, databases, extensionStore] = await Promise.all([
        import(new URL('./dist/web-storage.bundle.js', import.meta.url).href),
        listIndexedDbNames(),
        listExtensionStoreNamespaces(),
    ]);
    const usage = readLocalStorageUsage();
    const extensionSettings = readExtensionSettingsUsage(extension_settings, BUILTIN_EXTENSION_SETTINGS_KEYS);

    await showMountedPanelPopup({
        popupOptions: {
            allowVerticalScrolling: true,
            wide: false,
            large: false,
        },
        mountApp: (mount) => bundle.mountTauriTavernWebStorageApp(mount, {
            snapshot: {
                localStorage: { ...usage, nearlyFull: isLocalStorageNearlyFull(usage) },
                databases,
                extensionData: { extensionSettings, extensionStore },
            },
            actions: {
                cleanUp: confirmCleanup,
                cleanUpExtensionData: confirmExtensionDataCleanup,
                copyText: createCopyTextAction({ toast: true }),
            },
            tr: translate,
            initialTab,
        }),
    });
}

/** @param {{ extensionSettingsKeys: string[], extensionStoreNamespaces: string[] }} selection */
async function confirmExtensionDataCleanup(selection) {
    const count = selection.extensionSettingsKeys.length + selection.extensionStoreNamespaces.length;
    const content = document.createElement('div');
    content.className = 'flex-container flexFlowColumn';
    const title = document.createElement('b');
    title.textContent = translate('Delete {count} selected extension data items?').replace('{count}', String(count));
    const explanation = document.createElement('div');
    explanation.textContent = translate('This changes user data synchronized across devices. The app will reload after deletion.');
    content.append(title, explanation);
    const result = await callGenericPopup(content, POPUP_TYPE.CONFIRM, '', {
        okButton: translate('Delete and Reload'), cancelButton: translate('Cancel'), wide: false, large: false,
    });
    if (result !== POPUP_RESULT.AFFIRMATIVE) return;
    try {
        const report = await deleteSelectedExtensionData(selection, {
            extensionSettings,
            builtinKeys: BUILTIN_EXTENSION_SETTINGS_KEYS,
            saveSettings,
        });
        if (report.removedSettingsKeys.length === 0 && report.deletedNamespaces.length === 0) {
            throw new Error(translate('No selected extension data could be deleted.'));
        }
        saveExtensionDataCleanupReport(report);
        suppressLifecycleFlushForReload();
        window.location.reload();
    } catch (error) {
        toastr.error(String(error?.message ?? error), translate('Could not clean up extension data'));
    }
}

/** @param {import('../../../tauri/main/services/web-storage/web-storage.js').WebStorageCleanupReport} report */
function showCleanupReport(report) {
    const parts = [];
    if (report.removedKeys > 0) {
        parts.push(translate('Freed {size} of local storage.').replace('{size}', formatBytes(report.removedBytes)));
    }
    if (report.deletedDatabases > 0) {
        parts.push(translate('Deleted {count} databases from IndexedDB.').replace('{count}', String(report.deletedDatabases)));
    }
    toastr.success(parts.join(' '), translate('Web storage cleaned up'));

    if (report.failedDatabases.length > 0) {
        toastr.error(
            report.failedDatabases.map(failure => `${failure.name}: ${failure.message}`).join('; '),
            translate('Some IndexedDB data could not be deleted'),
            { timeOut: 0, extendedTimeOut: 0, closeButton: true },
        );
    }
}

function showExtensionDataCleanupReport(report) {
    const removed = report.removedSettingsKeys.length + report.deletedNamespaces.length;
    if (removed > 0) toastr.success(translate('Deleted {count} extension data items.').replace('{count}', String(removed)), translate('Extension data cleaned up'));
    if (report.failedNamespaces.length > 0) {
        toastr.error(report.failedNamespaces.map(failure => `${failure.namespace}: ${failure.message}`).join('; '), translate('Some extension data could not be deleted'), { timeOut: 0, extendedTimeOut: 0, closeButton: true });
    }
}

/**
 * Opens the manager from User Settings, reports the cleanup scheduled by the previous page, then
 * warns once if localStorage is nearly full.
 * @param {Promise<import('../../../tauri/main/services/web-storage/web-storage.js').WebStorageCleanupReport | null>} cleanup
 */
export async function installWebStorage(cleanup) {
    onDrawerHydrated('user-settings-block', () => {
        document.getElementById('web_storage_button')?.addEventListener('click', () => runOrPopup(openWebStorageManager));
    });
    document.getElementById('extension_data_button')?.addEventListener('click', () => runOrPopup(openExtensionDataManager));

    try {
        const report = await cleanup;
        if (report) {
            showCleanupReport(report);
        }
    } catch (error) {
        console.error('Web storage cleanup failed:', error);
        toastr.error(String(error?.message ?? error), translate('Could not clean up web storage'));
    }

    const extensionReport = consumeExtensionDataCleanupReport();
    if (extensionReport) showExtensionDataCleanupReport(extensionReport);

    if (isLocalStorageNearlyFull(readLocalStorageUsage())) {
        toastr.warning(
            translate('Extensions may fail to save data. Click here to review and free up space.'),
            translate('Web storage is nearly used up'),
            { timeOut: 15000, onclick: () => runOrPopup(openWebStorageManager) },
        );
    }
}
