import { translate } from '../../i18n.js';
import { toUserFacingErrorText } from '../../util/user-facing-error.js';
import {
    createCopyTextAction,
    createOpenWorldInfoEntryAction,
    ensureStylesheet,
    requireHostDevApi,
    showMountedPanelPopup,
} from './panel-popup.js';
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
    const { requestRaw, view, provenance } = preview;
    const timestampMs = Date.now();
    previews.latest = {
        requestRaw,
        kept: { view, provenance: provenance ?? null, timestampMs },
    };
    return { preview, timestampMs, earlier: previews.earlier };
}

/**
 * Opens the request inspector on the next request or on the newest sent one.
 * @param {{ select: 'preview' | 'latest' }} options
 */
export async function openRequestInspector({ select }) {
    const dev = requireHostDevApi();
    ensureStylesheet(STYLE_ID, new URL('./request-inspector-app.css', import.meta.url).href);

    const [bundle, keep] = await Promise.all([
        import(new URL('./dist/request-inspector.bundle.js', import.meta.url).href),
        dev.llmApiLogs.getKeep(),
    ]);
    const entries = await dev.llmApiLogs.index({ limit: keep });
    const worldInfoApi = window.__TAURITAVERN__?.api?.worldInfo;
    const openWorldInfoEntry = typeof worldInfoApi?.openEntry === 'function'
        ? (ref) => worldInfoApi.openEntry(ref)
        : undefined;

    // The island scrolls its own body under a fixed bar.
    await showMountedPanelPopup({
        mountClassName: 'tt-ri-mount',
        popupClassName: POPUP_CLASS,
        popupOptions: { allowVerticalScrolling: false },
        mountApp: (mount, { closePopup }) => bundle.mountTauriTavernRequestInspectorApp(mount, {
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
                copyText: createCopyTextAction({ toast: true }),
                openTextViewer: (options) => runTaskOrPopup(() => openFullscreenTextViewer(options)),
                ...(openWorldInfoEntry
                    ? { openWorldInfoEntry: createOpenWorldInfoEntryAction(openWorldInfoEntry, closePopup) }
                    : {}),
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
