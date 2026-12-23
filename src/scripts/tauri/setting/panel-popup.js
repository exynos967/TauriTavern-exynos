import { POPUP_TYPE, Popup } from '../../popup.js';
import { translate } from '../../i18n.js';
import { writeClipboardText } from '../../../tauri-bridge.js';
import { runTaskOrPopup } from './setting-panel/popup-utils.js';

export const TAURITAVERN_PANEL_POPUP_CLASS = 'tt-tauritavern-panel-popup';

export function requireHostDevApi() {
    const api = window.__TAURITAVERN__?.api?.dev;
    if (!api) {
        throw new Error('TauriTavern host dev API is unavailable');
    }
    return api;
}

export function createCopyTextAction({ toast = false } = {}) {
    return (text) => runTaskOrPopup(async () => {
        await writeClipboardText(String(text ?? ''));
        if (toast) {
            toastr.info(translate('Copied!'), '', { timeOut: 2000 });
        }
    });
}

/**
 * Opens a World Info entry in the main editor drawer, surfacing an explicit
 * warning when `{ opened: false }` and closing the enclosing modal popup once
 * the target entry is opened so it is not hidden behind the `<dialog>`.
 * @param {(ref: TauriTavernWorldInfoEntryRef) => Promise<{ opened?: boolean } | null | undefined>} openEntry
 * @param {() => Promise<unknown>} [closePopup]
 */
export function createOpenWorldInfoEntryAction(openEntry, closePopup) {
    return (ref) => runTaskOrPopup(async () => {
        const result = await openEntry(ref);
        if (!result?.opened) {
            toastr.warning(
                translate('Worldbook entry could not be opened — it may have been deleted.'),
                '',
                { timeOut: 3500 },
            );
            return { opened: false };
        }
        await closePopup?.();
        return { opened: true };
    });
}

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

    /** @type {Popup | null} */
    let activePopup = null;
    const closePopup = () => (activePopup ? activePopup.completeAffirmative() : Promise.resolve());
    const appHandle = mountApp(mount, { closePopup });
    try {
        const popup = createTauriTavernPanelPopup(mount, popupType, '', {
            okButton: translate('Close'),
            ...popupOptions,
        });
        activePopup = popup;
        if (popupClassName) {
            popup.dlg.classList.add(popupClassName);
        }
        return await popup.show();
    } finally {
        activePopup = null;
        appHandle.unmount();
    }
}
