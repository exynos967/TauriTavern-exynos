// @ts-check

import { DYNAMIC_THEME_CHANGED_EVENT } from '../../../../tauri/main/services/dynamic-theme/constants.js';

/**
 * @param {ReturnType<import('./settings-patch.js').buildTauriTavernSettingsUpdate>} update
 * @param {Record<string, any>} updatedSettings
 */
export function applyTauriTavernSettingsUpdateEffects(update, updatedSettings) {
    const { changes } = update;

    if (changes.dynamicTheme) {
        window.dispatchEvent(new CustomEvent(DYNAMIC_THEME_CHANGED_EVENT, {
            detail: updatedSettings.dynamic_theme,
        }));
    }

    if (
        changes.chatVirtualizationEnabled
        || changes.coldSwipesEnabled
        || changes.codeMirrorEditorEnabled
        || changes.avatarPersonaOriginalImagesEnabled
    ) {
        window.location.reload();
    }
}
