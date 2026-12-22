import { POPUP_RESULT, POPUP_TYPE, callGenericPopup } from './popup.js';
import { renderTemplateAsync } from './templates.js';
import { humanFileSize } from './utils.js';
import { extractErrorText } from './util/command-error-utils.js';
import { exportUserBackupArchive } from './tauri/ipc/archive-export-ipc.js';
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

/**
 * Backup user data via host archive-export IPC.
 * @param {string} [handle]
 * @param {function} [callback]
 * @returns {Promise<void>}
 */
export async function backupUserData(handle = getCurrentUserHandle(), callback = () => {}) {
    try {
        toastr.info('Please wait while the backup is prepared.', 'Backup Requested');
        const payload = await exportUserBackupArchive(handle);

        if (payload?.includes_secrets === false) {
            toastr.warning('The backup will not include secrets because Allow Keys Exposure is disabled in TauriTavern Settings.', 'Secrets Not Included');
        }
        if (payload?.delivered) {
            toastr.success('User backup exported.', 'Backup Complete');
        }
    } catch (error) {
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
