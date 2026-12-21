// @ts-check

import { translate } from '../../i18n.js';
import { buildScopedRuntimeContextAndFallback } from '../../../tauri/main/services/tavern-helper/scoped-script-utils.js';
import { ensureStylesheet, showMountedPanelPopup } from './panel-popup.js';

const STYLE_ID = 'tauritavern-script-manager-style';
const POPUP_CLASS = 'tt-script-manager-popup';

/**
 * Resolves the active SillyTavern chat context using the canonical adapter so
 * preset and character scope owner IDs match `ScopedScriptRuntime` and Rust.
 *
 * @returns {TauriTavernHelperChatContext}
 */
function resolveCurrentScriptContext() {
    const st = /** @type {Record<string, any> | null} */ (
        /** @type {any} */ (globalThis.window)?.SillyTavern?.getContext?.() ?? null
    );
    let chatRef;
    try {
        chatRef = window.__TAURITAVERN__?.api?.chat?.current?.ref?.() ?? undefined;
    } catch {
        chatRef = undefined;
    }
    return buildScopedRuntimeContextAndFallback({
        st,
        ...(chatRef ? { chatRef } : {}),
        epoch: 0,
    }).ctx;
}

/**
 * Opens the first-party TavernHelper Script Manager popup island.
 *
 * @param {{ initialScope?: 'all' | TauriTavernScriptScopeKind }} [options]
 * @returns {Promise<void>}
 */
export async function openScriptManagerPanel({ initialScope = 'all' } = {}) {
    const host = window.__TAURITAVERN__;
    const tavernHelper = host?.api?.tavernHelper ?? window.__tauritavernTavernHelper;
    if (!tavernHelper) {
        throw new Error('TavernHelper host API is unavailable');
    }

    const runtime = host?.services?.scopedScriptRuntime ?? window.__tauritavernScopedScriptRuntime ?? null;

    ensureStylesheet(STYLE_ID, new URL('./script-manager-app.css', import.meta.url).href);
    const bundle = await import(new URL('./dist/script-manager.bundle.js', import.meta.url).href);
    await showMountedPanelPopup({
        mountClassName: 'tt-sm-mount',
        popupClassName: POPUP_CLASS,
        popupOptions: { allowVerticalScrolling: false },
        mountApp: (/** @type {HTMLElement} */ mount) => bundle.mountTauriTavernScriptManagerApp(mount, {
            api: tavernHelper,
            runtime,
            getContext: resolveCurrentScriptContext,
            initialScope,
            tr: translate,
        }),
    });
}
