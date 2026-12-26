import { Popup, POPUP_RESULT, POPUP_TYPE, callGenericPopup } from './popup.js';
import { renderTemplateAsync } from './templates.js';
import { humanFileSize } from './utils.js';
import { extractErrorText } from './util/command-error-utils.js';
import {
    cancelDataArchiveJob,
    discardExportDataArchive,
    getDataArchiveJobStatus,
    saveExportDataArchive,
    startExportUserBackupArchive,
} from './tauri/ipc/archive-export-ipc.js';
import {
    getSettingsSnapshots,
    loadSettingsSnapshot,
    makeSettingsSnapshot,
    restoreSettingsSnapshot,
} from './tauri/ipc/settings-ipc.js';
import { onDrawerHydrated } from '../tauri/main/services/drawer-runtime/drawer-hydrator.js';

/**
 * Single-user host runtime state (multi-user Node account routes are not used in TauriTavern).
 */
export let currentUser = null;
export let accountsEnabled = false;

/**
 * Compatibility no-op for upstream startup call sites.
 * @param {boolean} _isEnabled
 * @returns {Promise<void>}
 */
export async function setUserControls(_isEnabled) {
    accountsEnabled = false;
}

/**
 * Check if the current user is an admin.
 * @returns {boolean}
 */
export function isAdmin() {
    return true;
}

/**
 * Gets the handle string of the current user.
 * @returns {string}
 */
export function getCurrentUserHandle() {
    return currentUser?.handle || 'default-user';
}

const USER_BACKUP_POLL_INTERVAL_MS = 250;
const TERMINAL_JOB_STATES = new Set(['completed', 'failed', 'cancelled']);

function formatBackupJobStatus(status) {
    const stage = String(status?.stage || '').trim();
    const message = String(status?.message || '').trim();
    const progress = Number(status?.progress_percent);

    const parts = [];
    if (stage) {
        parts.push(stage);
    }
    if (Number.isFinite(progress)) {
        parts.push(`${progress.toFixed(1)}%`);
    }
    if (message) {
        parts.push(message);
    }

    return parts.join(' | ');
}

function sleep(ms) {
    return new Promise((resolve) => setTimeout(resolve, ms));
}

async function closeProgressPopup(popup, popupPromise) {
    for (let attempt = 0; attempt < 5; attempt += 1) {
        if (!popup.dlg.isConnected || popup.dlg.hasAttribute('closing')) {
            break;
        }
        const closeResult = await popup.complete(POPUP_RESULT.AFFIRMATIVE);
        if (closeResult !== undefined || !popup.dlg.isConnected || popup.dlg.hasAttribute('closing')) {
            break;
        }
        await Promise.resolve();
    }
    if (!popup.dlg.isConnected || popup.dlg.hasAttribute('closing')) {
        await popupPromise;
    }
}

/**
 * Backup user data via host archive-export job IPC.
 * @param {string} [handle]
 * @param {function} [callback]
 * @returns {Promise<void>}
 */
export async function backupUserData(handle = getCurrentUserHandle(), callback = () => {}) {
    let activeJobId = '';
    let jobHandled = false;
    try {
        const { job_id: jobId, includes_secrets: includesSecrets } = await startExportUserBackupArchive(handle);
        activeJobId = jobId;

        const content = document.createElement('div');
        const heading = document.createElement('h3');
        heading.textContent = 'Preparing User Backup';
        const statusElement = document.createElement('p');
        statusElement.setAttribute('role', 'status');
        statusElement.setAttribute('aria-live', 'polite');
        statusElement.textContent = 'Preparing backup...';
        content.append(heading, statusElement);

        let jobFinished = false;
        let cancelRequested = false;
        let lastStatusText = statusElement.textContent;

        const popup = new Popup(content, POPUP_TYPE.TEXT, '', {
            label: heading,
            okButton: false,
            cancelButton: 'Cancel',
            allowEscapeClose: true,
            onClosing: (currentPopup) => {
                if (jobFinished) {
                    return true;
                }
                if (
                    (currentPopup.result === POPUP_RESULT.NEGATIVE || currentPopup.result === POPUP_RESULT.CANCELLED)
                    && !cancelRequested
                ) {
                    cancelRequested = true;
                    currentPopup.cancelButton.disabled = true;
                    statusElement.textContent = 'Cancellation requested...';
                    void cancelDataArchiveJob(jobId).catch((cancelError) => {
                        if (jobFinished) {
                            return;
                        }
                        cancelRequested = false;
                        currentPopup.cancelButton.disabled = false;
                        statusElement.textContent = lastStatusText;
                        toastr.error(
                            extractErrorText(cancelError) || 'Unknown error',
                            'Failed to cancel backup',
                        );
                    });
                }
                return false;
            },
        });

        const popupPromise = popup.show().catch(() => {});
        let finalStatus = null;

        try {
            while (true) {
                const status = await getDataArchiveJobStatus(jobId);
                const formattedStatus = formatBackupJobStatus(status);
                if (formattedStatus) {
                    lastStatusText = formattedStatus;
                    if (!cancelRequested) {
                        statusElement.textContent = formattedStatus;
                    }
                }

                if (TERMINAL_JOB_STATES.has(status?.state)) {
                    finalStatus = status;
                    break;
                }

                await sleep(USER_BACKUP_POLL_INTERVAL_MS);
            }
        } finally {
            jobFinished = true;
            await closeProgressPopup(popup, popupPromise);
        }

        if (finalStatus?.state === 'completed') {
            const saveResult = await saveExportDataArchive(jobId);
            jobHandled = true;
            if (includesSecrets === false) {
                toastr.warning('The backup will not include secrets because Allow Keys Exposure is disabled in TauriTavern Settings.', 'Secrets Not Included');
            }
            if (saveResult?.delivered) {
                toastr.success('User backup exported.', 'Backup Complete');
            }
            return;
        }

        if (finalStatus?.state === 'cancelled') {
            jobHandled = true;
            toastr.info('User backup cancelled.', 'Backup Cancelled');
            return;
        }

        if (finalStatus?.state === 'failed') {
            jobHandled = true;
        }

        throw new Error(finalStatus?.error || 'Unknown error');
    } catch (error) {
        if (activeJobId && !jobHandled) {
            await discardExportDataArchive(activeJobId).catch((discardError) => {
                console.warn('Failed to discard abandoned user backup job:', discardError);
            });
        }
        const errorMessage = extractErrorText(error) || 'Unknown error';
        toastr.error(errorMessage, 'Failed to backup user data');
        console.error('Error backing up user data:', error);
    } finally {
        callback();
    }
}

async function restoreSnapshot(name, callback) {
    try {
        const confirm = await callGenericPopup(
            `Are you sure you want to restore the settings from "${name}"?`,
            POPUP_TYPE.CONFIRM,
            '',
            { okButton: 'Restore', cancelButton: 'Cancel', wide: false, large: false },
        );

        if (confirm !== POPUP_RESULT.AFFIRMATIVE) {
            throw new Error('Restore snapshot cancelled');
        }

        try {
            await restoreSettingsSnapshot(name);
        } catch (error) {
            toastr.error(extractErrorText(error) || 'Unknown error', 'Failed to restore snapshot');
            throw new Error('Failed to restore snapshot', { cause: error });
        }

        callback();
    } catch (error) {
        console.error('Error restoring snapshot:', error);
    }
}

async function loadSnapshotContent(name) {
    try {
        return await loadSettingsSnapshot(name);
    } catch (error) {
        toastr.error(extractErrorText(error) || 'Unknown error', 'Failed to load snapshot content');
        console.error('Error loading snapshot content:', error);
    }
}

async function getSnapshots() {
    try {
        return await getSettingsSnapshots();
    } catch (error) {
        toastr.error(extractErrorText(error) || 'Unknown error', 'Failed to get settings snapshots');
        console.error('Error getting settings snapshots:', error);
        return [];
    }
}

async function makeSnapshot(callback) {
    try {
        await makeSettingsSnapshot();
        toastr.success('Snapshot created successfully', 'Snapshot Created');
        callback();
    } catch (error) {
        toastr.error(extractErrorText(error) || 'Unknown error', 'Failed to make snapshot');
        console.error('Error making snapshot:', error);
    }
}

async function viewSettingsSnapshots() {
    const template = $(await renderTemplateAsync('snapshotsView'));
    async function renderSnapshots() {
        const snapshots = await getSnapshots();
        template.find('.snapshotList').empty();

        for (const snapshot of snapshots.sort((a, b) => b.date - a.date)) {
            const snapshotBlock = template.find('.snapshotTemplate .snapshot').clone();
            snapshotBlock.find('.snapshotName').text(snapshot.name);
            snapshotBlock.find('.snapshotDate').text(new Date(snapshot.date).toLocaleString());
            snapshotBlock.find('.snapshotSize').text(humanFileSize(snapshot.size));
            snapshotBlock.find('.snapshotRestoreButton').on('click', async (e) => {
                e.stopPropagation();
                restoreSnapshot(snapshot.name, () => location.reload());
            });
            snapshotBlock.find('.inline-drawer-toggle').on('click', async () => {
                const contentBlock = snapshotBlock.find('.snapshotContent');
                if (!contentBlock.val()) {
                    const content = await loadSnapshotContent(snapshot.name);
                    contentBlock.val(content);
                }
            });
            template.find('.snapshotList').append(snapshotBlock);
        }
    }

    callGenericPopup(template, POPUP_TYPE.TEXT, '', { okButton: 'Close', wide: false, large: false, allowVerticalScrolling: true });
    template.find('.makeSnapshotButton').on('click', () => makeSnapshot(renderSnapshots));
    renderSnapshots();
}

jQuery(() => {
    onDrawerHydrated('user-settings-block', () => {
        $('#settings_snapshots_button').on('click', () => {
            viewSettingsSnapshots();
        });
    });
});
