// @ts-check

import { flushGlobalVariables } from '../setting/global-variables-persistence.js';
import { flushLifecycleState } from '../../../tauri/main/services/lifecycle/lifecycle-flush-service.js';
import { hostInvoke } from '../host-invoke.js';

/**
 * Flushes pending lifecycle state and global variables before running an archive export/backup.
 * @param {string} reason
 * @returns {Promise<void>}
 */
export async function flushBeforeArchiveExport(reason) {
    await flushLifecycleState(reason);
    await flushGlobalVariables(reason);
}

/**
 * Flushes pending state, then starts a full data-migration archive export job.
 * @param {(command: string, args?: Record<string, any>) => Promise<any>} [invokeFn=hostInvoke]
 * @returns {Promise<string>}
 */
export async function startExportDataArchive(invokeFn = hostInvoke) {
    await flushBeforeArchiveExport('backup:data-migration-export');
    const rawJobId = await invokeFn('start_export_data_archive');
    const jobId = String(rawJobId || '').trim();
    if (!jobId) {
        throw new Error('Export job id is missing');
    }
    return jobId;
}

/**
 * Flushes pending state, then exports a user backup archive for the given handle.
 * @param {string} handle
 * @param {(command: string, args?: Record<string, any>) => Promise<any>} [invokeFn=hostInvoke]
 * @returns {Promise<{ ok: true; delivered: boolean; includes_secrets: boolean }>}
 */
export async function exportUserBackupArchive(handle, invokeFn = hostInvoke) {
    const normalizedHandle = String(handle || '').trim();
    if (!normalizedHandle) {
        const error = /** @type {Error & { status?: number }} */ (
            new Error('Bad request: User handle is required for backup')
        );
        error.status = 400;
        throw error;
    }
    await flushBeforeArchiveExport('backup:users');
    const result = await invokeFn('export_user_backup_archive', { handle: normalizedHandle });
    return {
        ok: true,
        delivered: Boolean(result?.delivered),
        includes_secrets: Boolean(result?.includes_secrets),
    };
}
