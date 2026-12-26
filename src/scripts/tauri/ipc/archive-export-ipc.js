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
 * @typedef {{
 *   job_id?: string;
 *   kind?: string;
 *   state?: string;
 *   stage?: string;
 *   progress_percent?: number;
 *   message?: string;
 *   result?: Record<string, any> | null;
 *   error?: string | null;
 *   started_at?: string;
 *   finished_at?: string | null;
 * }} DataArchiveJobStatus
 */

/**
 * Validates and trims a user backup handle.
 * @param {string} handle
 * @returns {string}
 */
function normalizeBackupHandle(handle) {
    const normalizedHandle = String(handle || '').trim();
    if (!normalizedHandle) {
        const error = /** @type {Error & { status?: number }} */ (
            new Error('Bad request: User handle is required for backup')
        );
        error.status = 400;
        throw error;
    }
    return normalizedHandle;
}

/**
 * Validates and trims a data archive job id.
 * @param {string} jobId
 * @returns {string}
 */
function normalizeArchiveJobId(jobId) {
    const normalizedJobId = String(jobId || '').trim();
    if (!normalizedJobId) {
        const error = /** @type {Error & { status?: number }} */ (
            new Error('Bad request: Archive job id is required')
        );
        error.status = 400;
        throw error;
    }
    return normalizedJobId;
}

/**
 * Flushes pending state, then exports a user backup archive for the given handle.
 * @param {string} handle
 * @param {(command: string, args?: Record<string, any>) => Promise<any>} [invokeFn=hostInvoke]
 * @returns {Promise<{ ok: true; delivered: boolean; includes_secrets: boolean }>}
 */
export async function exportUserBackupArchive(handle, invokeFn = hostInvoke) {
    const normalizedHandle = normalizeBackupHandle(handle);
    await flushBeforeArchiveExport('backup:users');
    const result = await invokeFn('export_user_backup_archive', { handle: normalizedHandle });
    return {
        ok: true,
        delivered: Boolean(result?.delivered),
        includes_secrets: Boolean(result?.includes_secrets),
    };
}

/**
 * Flushes pending state, then starts a background user backup archive export job.
 * @param {string} handle
 * @param {(command: string, args?: Record<string, any>) => Promise<any>} [invokeFn=hostInvoke]
 * @returns {Promise<{ job_id: string; includes_secrets: boolean }>}
 */
export async function startExportUserBackupArchive(handle, invokeFn = hostInvoke) {
    const normalizedHandle = normalizeBackupHandle(handle);
    await flushBeforeArchiveExport('backup:users');
    const result = await invokeFn('start_export_user_backup_archive', { handle: normalizedHandle });
    const jobId = String(result?.job_id || '').trim();
    if (!jobId) {
        throw new Error('User backup export job id is missing');
    }
    return {
        job_id: jobId,
        includes_secrets: Boolean(result?.includes_secrets),
    };
}

/**
 * Queries the current status of a data archive job.
 * @param {string} jobId
 * @param {(command: string, args?: Record<string, any>) => Promise<any>} [invokeFn=hostInvoke]
 * @returns {Promise<DataArchiveJobStatus>}
 */
export async function getDataArchiveJobStatus(jobId, invokeFn = hostInvoke) {
    const normalizedJobId = normalizeArchiveJobId(jobId);
    return (await invokeFn('get_data_archive_job_status', { job_id: normalizedJobId })) || {};
}

/**
 * Requests cancellation of an active data archive job.
 * @param {string} jobId
 * @param {(command: string, args?: Record<string, any>) => Promise<any>} [invokeFn=hostInvoke]
 * @returns {Promise<void>}
 */
export async function cancelDataArchiveJob(jobId, invokeFn = hostInvoke) {
    const normalizedJobId = normalizeArchiveJobId(jobId);
    await invokeFn('cancel_data_archive_job', { job_id: normalizedJobId });
}

/**
 * Explicitly abandons an export job whose consumer is exiting without claiming delivery
 * (cancels an active job, or disposes and removes an already-completed unclaimed archive).
 * @param {string} jobId
 * @param {(command: string, args?: Record<string, any>) => Promise<any>} [invokeFn=hostInvoke]
 * @returns {Promise<void>}
 */
export async function discardExportDataArchive(jobId, invokeFn = hostInvoke) {
    const normalizedJobId = normalizeArchiveJobId(jobId);
    await invokeFn('discard_export_data_archive', { job_id: normalizedJobId });
}

/**
 * Saves/delivers the completed archive artifact for an export job.
 * @param {string} jobId
 * @param {(command: string, args?: Record<string, any>) => Promise<any>} [invokeFn=hostInvoke]
 * @returns {Promise<{ delivered: boolean }>}
 */
export async function saveExportDataArchive(jobId, invokeFn = hostInvoke) {
    const normalizedJobId = normalizeArchiveJobId(jobId);
    const result = await invokeFn('save_export_data_archive', { job_id: normalizedJobId });
    return {
        delivered: Boolean(result?.delivered),
    };
}
