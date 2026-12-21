import { eventSource, event_types } from '../../events.js';
import { TAURITAVERN_SETTINGS_BUTTON_ID } from './setting-panel/constants.js';
import { installPairingListener } from './setting-panel/pairing-listener.js';
import { installSyncListeners } from './setting-panel/sync-listeners.js';
import { onDrawerHydrated } from '../../../tauri/main/services/drawer-runtime/drawer-hydrator.js';

export async function installTauriTavernSettingsPanel() {
    const appReady = new Promise(resolve => eventSource.once(event_types.APP_READY, resolve));
    void Promise.all([installPairingListener(appReady), installSyncListeners(appReady)])
        .catch(error => console.error('Failed to install sync and pairing listeners:', error));

    // Receive host events now; importing application UI must wait for its initialization.
    await appReady;
    const { runOrPopup } = await import('./setting-panel/popup-utils.js');
    void import('./extension-menu-shortcuts.js')
        .then(({ renderExtensionMenuShortcuts }) => renderExtensionMenuShortcuts())
        .catch(error => console.error('Failed to install TauriTavern quick access menu:', error));
    void import('./request-inspector.js')
        .then(({ installRequestPreviewButton }) => installRequestPreviewButton())
        .catch(error => console.error('Failed to install the request preview button:', error));
    void import('./world-info-engine.js').then(({ installWorldInfoEngineButton }) => {
        onDrawerHydrated('WorldInfo', installWorldInfoEngineButton);
    }).catch(error => console.error('Failed to install World Info Engine button:', error));

    onDrawerHydrated('user-settings-block', () => {
        document.getElementById(TAURITAVERN_SETTINGS_BUTTON_ID)?.addEventListener('click', () => {
            runOrPopup(async () => {
                const { openTauriTavernSettingsPopup } = await import('./setting-panel/settings-popup.js');
                await openTauriTavernSettingsPopup();
            });
        });
    });
}
