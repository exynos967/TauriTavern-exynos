import { listen } from '../../../../tauri-bridge.js';
import { t, translate } from '../../../i18n.js';
import {
    SYNC_AUTOMATION_CHANGED_EVENT,
    SYNC_AUTOMATION_STATUS_CHANGED_EVENT,
    TT_SYNC_SERVERS_CHANGED_EVENT,
} from './constants.js';
import { formatBytes, formatTimestamp } from './formatters.js';
import { resolveSyncJobEventAction, syncFailureRequiresReload } from './sync-job-events.js';
import {
    isSyncReloadCommitted,
    markSyncReloadCommitted,
    prepareAndReloadAfterSync,
    setRemoteSyncReloadPending,
} from './sync-reload-state.js';

const SYNC_STYLE_ID = 'tauritavern-sync-style';

let syncProgressPopup = null;
let syncProgressApp = null;
let syncProgressOpening = null;
let syncProgressState = null;

export async function installSyncListeners(appReady) {
    await Promise.all([
        listen('sync:job', async (event) => {
            await appReady;
            await handleSyncJobEvent(event.payload);
        }),

        listen('sync_auto:status', () => {
            window.dispatchEvent(new Event(SYNC_AUTOMATION_STATUS_CHANGED_EVENT));
        }),

        listen('sync_auto:toast', async (event) => {
            await appReady;
            showSyncAutomationToast(event.payload);
            window.dispatchEvent(new Event(SYNC_AUTOMATION_CHANGED_EVENT));
        }),
    ]);
}

async function handleSyncJobEvent(payload) {
    const action = resolveSyncJobEventAction(payload);

    if (action.type === 'progress') {
        if (payload?.job?.origin?.type === 'remote_request') {
            setRemoteSyncReloadPending(true);
        }
        updateSyncProgress(action.title, action.payload);
        return;
    }

    if (action.type === 'report') {
        // Only inbound LAN requests produce reports here. The report handler
        // commits the reload synchronously before opening any dialog.
        await showSyncReportResult(action.report);
        return;
    }
}

export async function showSyncReportResult(report, {
    showLanCompleted = showLanSyncCompleted,
    showTtCompleted = showTtSyncCompleted,
    closeProgress = closeSyncProgressPopup,
    loadErrorPopup = () => import('./popup-utils.js'),
} = {}) {
    const result = report?.result;
    const isRemoteRequest = report?.job?.origin?.type === 'remote_request';
    const clearUncommittedRemotePull = () => {
        if (isRemoteRequest && !isSyncReloadCommitted()) {
            setRemoteSyncReloadPending(false);
        }
    };

    if (!result || result.status === 'remote_request_accepted') {
        clearUncommittedRemotePull();
        return;
    }

    if (result.status === 'failed') {
        const shouldReload = syncFailureRequiresReload(result);
        if (shouldReload) {
            markSyncReloadCommitted();
        } else {
            clearUncommittedRemotePull();
        }
        try {
            if (report?.job?.endpoint?.type === 'remote_server') {
                window.dispatchEvent(new Event(TT_SYNC_SERVERS_CHANGED_EVENT));
            }
            await closeProgress();
            const { showErrorPopup } = await loadErrorPopup();
            await showErrorPopup(result.message || 'Sync failed.');
        } finally {
            if (shouldReload) {
                prepareAndReloadAfterSync();
            }
        }
        return;
    }

    if (result.status !== 'completed') {
        clearUncommittedRemotePull();
        return;
    }

    const summary = result.summary;
    if (!summary) {
        if (report?.job?.endpoint?.type === 'lan_peer' || isRemoteRequest) {
            await showLanCompleted({ files_total: 0, bytes_total: 0, files_deleted: 0 });
        } else if (
            report?.job?.endpoint?.type === 'remote_server'
            && report?.job?.intent !== 'replicate_local_to_remote'
        ) {
            await showTtCompleted(
                { direction: 'Pull', files_total: 0, bytes_total: 0, files_deleted: 0 },
                { isRemoteRequest },
            );
        } else {
            clearUncommittedRemotePull();
        }
        return;
    }

    if (report?.job?.endpoint?.type === 'lan_peer') {
        await showLanCompleted(summary);
        return;
    }

    if (report?.job?.endpoint?.type === 'remote_server') {
        await showTtCompleted({
            direction: report?.job?.intent === 'replicate_local_to_remote' ? 'Push' : 'Pull',
            ...summary,
        }, { isRemoteRequest });
        if (!isSyncReloadCommitted()) {
            clearUncommittedRemotePull();
        }
        return;
    }

    if (isRemoteRequest) {
        markSyncReloadCommitted();
        await showLanCompleted(summary);
        return;
    }

    clearUncommittedRemotePull();
}

export async function showLanSyncCompleted(payload, {
    closeProgress = closeSyncProgressPopup,
    loadPopup = () => import('../../../popup.js'),
    prepareReload = prepareAndReloadAfterSync,
} = {}) {
    markSyncReloadCommitted();
    try {
        await closeProgress();
        const { callGenericPopup, POPUP_TYPE } = await loadPopup();

        const files = payload.files_total;
        const bytes = payload.bytes_total;
        const deleted = payload.files_deleted;
        const message = [
            translate('LAN Sync completed.'),
            t`Files: ${files}`,
            typeof deleted === 'number' && deleted > 0 ? t`Deleted: ${deleted}` : null,
            t`Bytes: ${formatBytes(bytes)}`,
            '',
            translate('The app will now reload to refresh data.'),
        ].filter(Boolean).join('\n');
        await callGenericPopup(message, POPUP_TYPE.TEXT, '', {
            okButton: translate('OK'),
            allowVerticalScrolling: true,
            wide: false,
            large: false,
        });
    } finally {
        prepareReload();
    }
}

export async function showTtSyncCompleted(payload, {
    isRemoteRequest = false,
    closeProgress = closeSyncProgressPopup,
    loadPopup = () => import('../../../popup.js'),
    prepareReload = prepareAndReloadAfterSync,
} = {}) {
    const shouldReload = payload.direction === 'Pull';
    if (shouldReload) {
        markSyncReloadCommitted();
    }
    try {
        await closeProgress();
        const { callGenericPopup, POPUP_TYPE } = await loadPopup();
        window.dispatchEvent(new Event(TT_SYNC_SERVERS_CHANGED_EVENT));

        const files = payload.files_total;
        const bytes = payload.bytes_total;
        const deleted = payload.files_deleted;
        const direction = payload.direction === 'Push' ? translate('Push') : translate('Pull');

        const message = [
            t`TT-Sync ${direction} completed.`,
            t`Files: ${files}`,
            typeof deleted === 'number' && deleted > 0 ? t`Deleted: ${deleted}` : null,
            t`Bytes: ${formatBytes(bytes)}`,
            payload.direction === 'Pull' ? '' : null,
            payload.direction === 'Pull'
                ? translate('The app will now reload to refresh data.')
                : null,
        ].filter(Boolean).join('\n');

        await callGenericPopup(message, POPUP_TYPE.TEXT, '', {
            okButton: translate('OK'),
            allowVerticalScrolling: true,
            wide: false,
            large: false,
        });
    } finally {
        if (shouldReload) {
            prepareReload();
        } else if (isRemoteRequest && !isSyncReloadCommitted()) {
            setRemoteSyncReloadPending(false);
        }
    }
}

function showSyncAutomationToast(payload) {
    const detail = String(payload?.detail || '').trim();
    const message = [
        formatSyncAutomationToastMessage(payload),
        detail || null,
    ].filter(Boolean).join('\n');
    const title = translate('Auto sync');
    const options = { timeOut: 7000, extendedTimeOut: 3000, preventDuplicates: true };

    if (payload?.level === 'warning') {
        toastr.warning(message, title, options);
        return;
    }

    toastr.info(message, title, options);
}

function formatSyncAutomationToastMessage(payload) {
    const nextRunAtMs = payload?.next_run_at_ms ?? payload?.nextRunAtMs ?? null;
    if (nextRunAtMs) {
        const nextRun = formatTimestamp(nextRunAtMs);
        if (payload?.message === 'Auto sync upload has completed as scheduled.') {
            return t`Auto sync upload has completed as scheduled. Next sync time: ${nextRun}`;
        }
        if (payload?.message === 'Auto sync upload request has been accepted as scheduled.') {
            return t`Auto sync upload request has been accepted as scheduled. Next sync time: ${nextRun}`;
        }
    }

    return translate(payload?.message || 'Auto sync updated.');
}

function updateSyncProgress(title, payload) {
    syncProgressState = {
        title,
        payload,
    };

    if (syncProgressApp) {
        syncProgressApp.update(syncProgressState);
        return;
    }

    void ensureSyncProgressPopup();
}

async function ensureSyncProgressPopup() {
    if (syncProgressPopup) {
        return syncProgressPopup;
    }
    if (syncProgressOpening) {
        return syncProgressOpening;
    }

    syncProgressOpening = (async () => {
        const { ensureStylesheet } = await import('../panel-popup.js');
        ensureStylesheet(SYNC_STYLE_ID, new URL('./sync-app.css', import.meta.url).href);
        const { Popup, POPUP_TYPE } = await import('../../../popup.js');
        const bundle = await import(new URL('../dist/sync.bundle.js', import.meta.url).href);
        const mount = document.createElement('div');
        const initialState = syncProgressState || {
            title: 'Sync progress',
            payload: {
                phase: 'Starting',
                files_done: 0,
                files_total: 0,
                bytes_done: 0,
                bytes_total: 0,
                current_path: null,
            },
        };

        syncProgressApp = bundle.mountTauriTavernSyncProgressApp(mount, {
            ...initialState,
            tr: translate,
        });

        const popup = new Popup(mount, POPUP_TYPE.DISPLAY, '', {
            allowVerticalScrolling: true,
            wide: false,
            large: false,
        });

        syncProgressPopup = popup;
        void popup.show().finally(() => {
            cleanupSyncProgressPopup(popup);
        });

        return popup;
    })();

    return syncProgressOpening;
}

async function closeSyncProgressPopup() {
    if (syncProgressOpening) {
        await syncProgressOpening.catch(() => null);
    }

    const popup = syncProgressPopup;
    if (!popup) {
        syncProgressState = null;
        return;
    }

    await popup.completeAffirmative();
    cleanupSyncProgressPopup(popup);
}

function cleanupSyncProgressPopup(popup) {
    if (syncProgressPopup !== popup) {
        return;
    }

    syncProgressApp?.unmount();
    syncProgressPopup = null;
    syncProgressApp = null;
    syncProgressOpening = null;
    syncProgressState = null;
}
