import { t } from './i18n.js';
import { Popup, POPUP_RESULT } from './popup.js';

/**
 * Prompts the user to resolve a preset optimistic-locking conflict (HTTP 409)
 * without silently overwriting or looping retries.
 *
 * @param {{ name: string; isTemplate?: boolean }} options
 * @returns {Promise<'reload' | 'force' | 'cancel'>}
 */
export async function promptPresetConflictResolution({ name, isTemplate = false }) {
    if (typeof document === 'undefined') {
        return 'cancel';
    }

    const headerText = isTemplate
        ? t`Template conflict detected`
        : t`Preset conflict detected`;
    const bodyText = isTemplate
        ? t`Template "${name}" was modified in another window or session since it was loaded. Choose whether to reload the latest server version or explicitly overwrite it with your current changes.`
        : t`Preset "${name}" was modified in another window or session since it was loaded. Choose whether to reload the latest server version or explicitly overwrite it with your current changes.`;

    const result = await Popup.show.confirm(headerText, bodyText, {
        okButton: t`Reload latest`,
        cancelButton: t`Cancel`,
        defaultResult: POPUP_RESULT.AFFIRMATIVE,
        customButtons: [
            {
                text: t`Force overwrite`,
                result: POPUP_RESULT.CUSTOM1,
                classes: ['redWarningBG'],
                appendAtEnd: true,
            },
        ],
    });

    if (result === POPUP_RESULT.AFFIRMATIVE) {
        return 'reload';
    }
    if (result === POPUP_RESULT.CUSTOM1) {
        return 'force';
    }
    return 'cancel';
}
