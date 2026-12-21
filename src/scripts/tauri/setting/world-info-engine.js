import { ensureStylesheet, showMountedPanelPopup } from './panel-popup.js';

const STYLE_ID = 'tauritavern-world-info-engine-style';
const POPUP_CLASS = 'tt-world-info-engine-popup';

export async function openWorldInfoEnginePanel({ initialBook } = {}) {
    const host = window.__TAURITAVERN__?.api;
    if (!host?.worldInfo?.engine || !host?.chat?.state) throw new Error('World Info Engine host APIs are unavailable');
    ensureStylesheet(STYLE_ID, new URL('./world-info-engine-app.css', import.meta.url).href);
    const bundle = await import(new URL('./dist/world-info-engine.bundle.js', import.meta.url).href);
    await showMountedPanelPopup({ mountClassName: 'tt-wie-mount', popupClassName: POPUP_CLASS, popupOptions: { allowVerticalScrolling: false }, mountApp: mount => bundle.mountTauriTavernWorldInfoEngineApp(mount, { engine: host.worldInfo.engine, state: host.chat.state, initialBook }) });
}

export function installWorldInfoEngineButton() {
    const button = document.getElementById('world_info_engine_button');
    button?.addEventListener('click', () => void openWorldInfoEnginePanel({ initialBook: document.querySelector('#world_editor_select')?.value }));
}
