import { translate } from '../../i18n.js';
import { toUserFacingErrorText } from '../../util/user-facing-error.js';
import {
    applyGlobalWorldbooks,
    getGlobalWorldbookLoadouts,
    getSelectedGlobalWorldbooks,
    saveGlobalWorldbookLoadouts,
} from '../../world-info.js';
import {
    createCopyTextAction,
    createOpenWorldInfoEntryAction,
    ensureStylesheet,
    showMountedPanelPopup,
} from './panel-popup.js';
import { runOrPopup, showErrorPopup } from './setting-panel/popup-utils.js';

const STYLE_ID = 'tauritavern-world-info-engine-style';
const POPUP_CLASS = 'tt-world-info-engine-popup';

/**
 * Opens the first-party World Info Engine popup panel.
 * @param {{ initialBook?: string }} [options]
 */
export async function openWorldInfoEnginePanel({ initialBook } = {}) {
    const host = window.__TAURITAVERN__?.api;
    if (!host?.worldInfo?.engine || typeof host.worldInfo.openEntry !== 'function' || !host?.chat?.state) {
        throw new Error('World Info Engine host APIs are unavailable');
    }

    ensureStylesheet(STYLE_ID, new URL('./world-info-engine-app.css', import.meta.url).href);
    const bundle = await import(new URL('./dist/world-info-engine.bundle.js', import.meta.url).href);
    const normalizedBook = typeof initialBook === 'string' && initialBook.trim() !== ''
        ? initialBook.trim()
        : undefined;

    await showMountedPanelPopup({
        mountClassName: 'tt-wie-mount',
        popupClassName: POPUP_CLASS,
        popupOptions: {
            label: translate('World Info Engine'),
            allowVerticalScrolling: false,
        },
        mountApp: (mount, { closePopup }) => bundle.mountTauriTavernWorldInfoEngineApp(mount, {
            engine: host.worldInfo.engine,
            state: host.chat.state,
            loadouts: {
                getActiveBooks: () => getSelectedGlobalWorldbooks(),
                listLoadouts: () => getGlobalWorldbookLoadouts(),
                saveLoadouts: (loadouts) => saveGlobalWorldbookLoadouts(loadouts),
                applyActiveBooks: (books) => applyGlobalWorldbooks(books),
            },
            actions: {
                openEntry: createOpenWorldInfoEntryAction((ref) => host.worldInfo.openEntry(ref), closePopup),
                copyText: createCopyTextAction({ toast: true }),
                reportError: (error) => { void showErrorPopup(error); },
                errorText: toUserFacingErrorText,
            },
            tr: translate,
            ...(normalizedBook !== undefined ? { initialBook: normalizedBook } : {}),
        }),
    });
}

export function installWorldInfoEngineButton() {
    const button = document.getElementById('world_info_engine_button');
    if (!button || button.dataset.ttWieBound === 'true') {
        return;
    }
    button.dataset.ttWieBound = 'true';
    button.addEventListener('click', () => {
        const select = document.querySelector('#world_editor_select');
        const selectedBook = select instanceof HTMLSelectElement && select.value !== ''
            ? (select.selectedOptions[0]?.textContent?.trim() ?? '')
            : '';
        runOrPopup(() => openWorldInfoEnginePanel({ initialBook: selectedBook || undefined }));
    });
}
