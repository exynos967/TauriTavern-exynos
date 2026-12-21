// @ts-check

import { hostPlatform, isDesktopHost } from '../../../util/host-identity.js';
import {
    getChatBackupStorageStats,
    getGenerationNotificationState,
    getRuntimePaths,
    getTauriTavernSettings,
} from '../../../../tauri-bridge.js';
import { getActiveIosPolicyCapabilities } from '../../../tauritavern/ios-policy.js';
import { isOledBackgroundEnabled } from '../oled-background.js';
import { createDataRootState, createTauriTavernSettingsState } from './settings-state.js';

/**
 * @param {{ backgroundShowsProgressUi: boolean }} notificationState
 */
export function resolveTauriTavernSettingsCapabilities(notificationState) {
    const iosCaps = getActiveIosPolicyCapabilities();
    const supportsDataRootSelection = isDesktopHost();

    return {
        requestProxyAllowed: iosCaps?.network?.request_proxy !== false,
        lanSyncAllowed: iosCaps?.sync?.lan !== false,
        supportsCloseToTrayOnClose: hostPlatform() === 'windows',
        supportsDataRootSelection,
        backgroundShowsProgressUi: notificationState.backgroundShowsProgressUi,
    };
}

/**
 * @param {unknown} stats
 * @returns {{ originalBytes: number, storedBytes: number } | null}
 */
function normalizeChatBackupStorageStats(stats) {
    if (stats === null) {
        return null;
    }

    const record = stats && typeof stats === 'object' ? /** @type {Record<string, unknown>} */ (stats) : null;
    const originalBytes = Number(record?.original_bytes);
    const storedBytes = Number(record?.stored_bytes);
    if (
        !Number.isSafeInteger(originalBytes)
        || originalBytes < 0
        || !Number.isSafeInteger(storedBytes)
        || storedBytes < 0
    ) {
        throw new Error('TauriTavern settings: invalid chat backup storage stats');
    }

    return { originalBytes, storedBytes };
}

export async function loadChatBackupStorageStats() {
    return normalizeChatBackupStorageStats(await getChatBackupStorageStats());
}

export async function loadTauriTavernSettingsViewModel() {
    const [settings, notificationState] = await Promise.all([
        getTauriTavernSettings(),
        getGenerationNotificationState(),
    ]);
    if (typeof notificationState?.backgroundShowsProgressUi !== 'boolean') {
        throw new Error('TauriTavern settings: invalid generation notification capability state');
    }
    const capabilities = resolveTauriTavernSettingsCapabilities(notificationState);
    const { supportsDataRootSelection } = capabilities;
    const runtimePaths = supportsDataRootSelection ? await getRuntimePaths() : null;

    return {
        capabilities,
        dataRoot: createDataRootState(runtimePaths),
        values: {
            ...createTauriTavernSettingsState(settings),
            oledBackgroundEnabled: isOledBackgroundEnabled(),
        },
    };
}
