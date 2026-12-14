import { POPUP_TYPE, Popup } from '../../popup.js';
import { translate } from '../../i18n.js';

export const TAURITAVERN_PANEL_POPUP_CLASS = 'tt-tauritavern-panel-popup';

export function ensureStylesheet(id, href) {
    if (document.getElementById(id)) {
        return;
    }

    const link = document.createElement('link');
    link.id = id;
    link.rel = 'stylesheet';
    link.href = href;
    document.head.appendChild(link);
}

export function createTauriTavernPanelPopup(content, type, inputValue = '', options = {}) {
    const popup = new Popup(content, type, inputValue, options);
    popup.dlg.classList.add(TAURITAVERN_PANEL_POPUP_CLASS);
    return popup;
}

export function callTauriTavernPanelPopup(content, type, inputValue = '', options = {}) {
    return createTauriTavernPanelPopup(content, type, inputValue, options).show();
}

export async function showMountedPanelPopup({
    mountClassName = '',
    popupClassName = '',
    popupType = POPUP_TYPE.TEXT,
    popupOptions = {},
    mountApp,
}) {
    const mount = document.createElement('div');
    if (mountClassName) {
        mount.className = mountClassName;
    }

    const appHandle = mountApp(mount);
    try {
        const popup = createTauriTavernPanelPopup(mount, popupType, '', {
            okButton: translate('Close'),
            ...popupOptions,
        });
        if (popupClassName) {
            popup.dlg.classList.add(popupClassName);
        }
        return await popup.show();
    } finally {
        appHandle.unmount();
    }
}
