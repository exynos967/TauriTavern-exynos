import { translate } from '../../i18n.js';
import { trimFrontendLogEntriesInPlace } from '../../../tauri/main/services/dev-logging/frontend-log-retention.js';
import { showErrorPopup } from './setting-panel/popup-utils.js';
import {
    createCopyTextAction,
    ensureStylesheet,
    requireHostDevApi,
    showMountedPanelPopup,
} from './panel-popup.js';

const DEV_LOGS_STYLE_ID = 'tauritavern-dev-logs-style';
const DEV_LOGS_POPUP_CLASS = 'tt-dev-logs-popup';

async function importDevLogsBundle() {
    return import(new URL('./dist/dev-logs.bundle.js', import.meta.url).href);
}

function createActions() {
    return {
        copyText: createCopyTextAction(),
        reportError: (error) => showErrorPopup(error),
    };
}

async function openDevLogsPopup(options) {
    ensureStylesheet(DEV_LOGS_STYLE_ID, new URL('./dev-logs-app.css', import.meta.url).href);

    const bundle = await importDevLogsBundle();
    await showMountedPanelPopup({
        popupClassName: DEV_LOGS_POPUP_CLASS,
        popupOptions: { allowVerticalScrolling: true },
        mountApp: (mount) => bundle.mountTauriTavernDevLogsApp(mount, {
            ...options,
            actions: createActions(),
            tr: translate,
        }),
    });
}

export async function openFrontendLogsPanel() {
    const devApi = requireHostDevApi();
    const [consoleCaptureEnabled, initialEntries] = await Promise.all([
        devApi.frontendLogs.getConsoleCaptureEnabled(),
        devApi.frontendLogs.list(),
    ]);

    await openDevLogsPopup({
        title: 'Frontend Logs',
        initialEntries,
        consoleCaptureEnabled,
        showConsoleCapture: true,
        trimEntriesInPlace: trimFrontendLogEntriesInPlace,
        client: {
            subscribe: (handler) => devApi.frontendLogs.subscribe(handler),
            setConsoleCaptureEnabled: (enabled) => devApi.frontendLogs.setConsoleCaptureEnabled(enabled),
        },
    });
}

export async function openBackendLogsPanel() {
    const devApi = requireHostDevApi();
    const initialEntries = await devApi.backendLogs.tail({ limit: 800 });

    await openDevLogsPopup({
        title: 'Backend Logs',
        initialEntries,
        client: {
            subscribe: (handler) => devApi.backendLogs.subscribe(handler),
        },
    });
}
