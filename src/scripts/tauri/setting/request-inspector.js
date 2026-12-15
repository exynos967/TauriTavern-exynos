import { translate } from '../../i18n.js';
import { toUserFacingErrorText } from '../../util/user-facing-error.js';
import { writeClipboardText } from '../../../tauri-bridge.js';
import { ensureStylesheet, showMountedPanelPopup } from './panel-popup.js';
import { runOrPopup, runTaskOrPopup, showErrorPopup } from './setting-panel/popup-utils.js';
import { openFullscreenTextViewer } from './text-viewer-popup.js';
import { onDrawerHydrated } from '../../../tauri/main/services/drawer-runtime/drawer-hydrator.js';

const STYLE_ID = 'tauritavern-request-inspector-style';
const POPUP_CLASS = 'tt-request-inspector-popup';
const PREVIEW_BUTTON_SELECTOR = '.tt-request-preview-button';

/**
 * The last preview and the one before it that differed. They outlive the popup:
 * a preset is edited with the popup closed, and the comparison is across that edit.
 */
const previews = { latest: null, earlier: null };

async function assemblePreview(dev) {
    const preview = await dev.requestInspector.preview();
    const { latest } = previews;
    if (latest && latest.requestRaw !== preview.requestRaw) {
        previews.earlier = latest.kept;
    }
    const { requestRaw, view, promptSources, toolSources, promptNames, chatHistory } = preview;
    const timestampMs = Date.now();
    previews.latest = {
        requestRaw,
        kept: { view, promptSources, toolSources, promptNames, chatHistory, timestampMs },
    };
    return { preview, timestampMs, earlier: previews.earlier };
}

/**
 * Opens the request inspector on the next request or on the newest sent one.
 * @param {{ select: 'preview' | 'latest' }} options
 */
export async function openRequestInspector({ select }) {
    const dev = window.__TAURITAVERN__?.api?.dev;
    if (!dev) {
        throw new Error('TauriTavern host dev API is unavailable');
    }
    ensureStylesheet(STYLE_ID, new URL('./request-inspector-app.css', import.meta.url).href);

    const [bundle, keep] = await Promise.all([
        import(new URL('./dist/request-inspector.bundle.js', import.meta.url).href),
        dev.llmApiLogs.getKeep(),
    ]);
    const entries = await dev.llmApiLogs.index({ limit: keep });

    // The island scrolls its own body under a fixed bar.
    await showMountedPanelPopup({
        mountClassName: 'tt-ri-mount',
        popupClassName: POPUP_CLASS,
        popupOptions: { allowVerticalScrolling: false },
        mountApp: (mount) => bundle.mountTauriTavernRequestInspectorApp(mount, {
            keep,
            entries,
            select,
            client: {
                index: (options) => dev.llmApiLogs.index(options),
                getLogView: (id) => dev.requestInspector.getLogView(id),
                getLogText: (id) => dev.llmApiLogs.getPreview(id),
                getRaw: (id) => dev.llmApiLogs.getRaw(id),
                subscribeIndex: (handler) => dev.llmApiLogs.subscribeIndex(handler),
                setKeep: (value) => dev.llmApiLogs.setKeep(value),
                preview: () => assemblePreview(dev),
            },
            actions: {
                copyText: (text) => runTaskOrPopup(async () => {
                    await writeClipboardText(text);
                    toastr.info(translate('Copied!'), '', { timeOut: 2000 });
                }),
                openTextViewer: (options) => runTaskOrPopup(() => openFullscreenTextViewer(options)),
                reportError: (error) => showErrorPopup(error),
                errorText: toUserFacingErrorText,
            },
            tr: translate,
        }),
    });
}

/** The Prompt Manager rebuilds its header, so the button is found when clicked. */
export function installRequestPreviewButton() {
    onDrawerHydrated('left-nav-panel', () => {
        document.getElementById('completion_prompt_manager')?.addEventListener('click', (event) => {
            if (event.target instanceof Element && event.target.closest(PREVIEW_BUTTON_SELECTOR)) {
                runOrPopup(() => openRequestInspector({ select: 'preview' }));
            }
        });
    });
}
