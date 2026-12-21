import { callGenericPopup, POPUP_TYPE } from '../../../popup.js';
import { translate } from '../../../i18n.js';
import { toUserFacingErrorText } from '../../../util/user-facing-error.js';

export function createPopupColumn() {
    const root = document.createElement('div');
    root.className = 'flex-container flexFlowColumn';
    root.style.gap = '10px';
    return root;
}

export async function showTextPopup(content, { okButton = translate('OK') } = {}) {
    await callGenericPopup(content, POPUP_TYPE.TEXT, '', {
        okButton,
        allowVerticalScrolling: true,
        wide: false,
        large: false,
    });
}

export async function showErrorPopup(error) {
    await showTextPopup(toUserFacingErrorText(error));
}

export async function runTaskOrPopup(task) {
    try {
        return await task();
    } catch (error) {
        await showErrorPopup(error);
        return undefined;
    }
}

export function runOrPopup(task) {
    void runTaskOrPopup(task);
}
