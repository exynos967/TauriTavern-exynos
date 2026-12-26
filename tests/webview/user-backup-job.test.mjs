import { expect, onTestFinished, rs, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

function recordToastr(window) {
    const calls = { info: [], warning: [], success: [], error: [] };
    for (const level of Object.keys(calls)) {
        const original = window.toastr[level].bind(window.toastr);
        window.toastr[level] = (...args) => {
            calls[level].push(args);
            return original(...args);
        };
    }
    return calls;
}

test('backupUserData reports live job progress, saves on completion, warns when secrets are excluded, and runs callback', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');

    const { Popup } = await load('scripts/popup.js');
    const { backupUserData } = await load('scripts/user.js');
    const toastrCalls = recordToastr(window);

    const poll2Entered = Promise.withResolvers();
    const poll2Release = Promise.withResolvers();
    const poll3Entered = Promise.withResolvers();
    const poll3Release = Promise.withResolvers();

    const startedHandles = [];
    const savedJobIds = [];
    const discardedJobIds = [];
    let pollCount = 0;

    const baseInvoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args, ...rest) => {
        switch (command) {
            case 'start_export_user_backup_archive':
                startedHandles.push(args?.handle);
                return { job_id: 'backup-job-1', includes_secrets: false };
            case 'get_data_archive_job_status':
                expect(args?.job_id).toBe('backup-job-1');
                pollCount += 1;
                if (pollCount === 1) {
                    return {
                        job_id: 'backup-job-1',
                        kind: 'export',
                        state: 'running',
                        stage: 'scanning',
                        progress_percent: 25,
                        message: 'Scanning user files',
                    };
                }
                if (pollCount === 2) {
                    poll2Entered.resolve();
                    await poll2Release.promise;
                    return {
                        job_id: 'backup-job-1',
                        kind: 'export',
                        state: 'running',
                        stage: 'archiving',
                        progress_percent: 72.5,
                        message: 'Writing archive',
                    };
                }
                poll3Entered.resolve();
                await poll3Release.promise;
                return {
                    job_id: 'backup-job-1',
                    kind: 'export',
                    state: 'completed',
                    stage: 'completed',
                    progress_percent: 100,
                    message: 'Backup complete',
                };
            case 'save_export_data_archive':
                savedJobIds.push(args?.job_id);
                return { delivered: true };
            case 'discard_export_data_archive':
                discardedJobIds.push(args?.job_id);
                return undefined;
            default:
                return baseInvoke(command, args, ...rest);
        }
    };

    const callback = rs.fn();
    const backupDone = backupUserData('alice', callback);

    await poll2Entered.promise;
    const popup = Popup.util.popups.at(-1);
    expect(popup).toBeTruthy();
    expect(popup.dlg.open).toBe(true);
    expect(popup.content.querySelector('h3')?.textContent).toBe('Preparing User Backup');
    const statusNode = popup.dlg.querySelector('[role="status"][aria-live="polite"]');
    expect(statusNode?.textContent).toBe('scanning | 25.0% | Scanning user files');

    poll2Release.resolve();
    await poll3Entered.promise;
    expect(statusNode?.textContent).toBe('archiving | 72.5% | Writing archive');

    poll3Release.resolve();
    await backupDone;

    expect(startedHandles).toEqual(['alice']);
    expect(savedJobIds).toEqual(['backup-job-1']);
    expect(discardedJobIds).toEqual([]);
    expect(popup.dlg.isConnected).toBe(false);
    expect(toastrCalls.warning).toEqual([[
        'The backup will not include secrets because Allow Keys Exposure is disabled in TauriTavern Settings.',
        'Secrets Not Included',
    ]]);
    expect(toastrCalls.success).toEqual([['User backup exported.', 'Backup Complete']]);
    expect(toastrCalls.error).toEqual([]);
    expect(callback).toHaveBeenCalledTimes(1);
});

test('backupUserData cancels mid-backup from popup Cancel button, waits for cancelled state, skips save, and runs callback', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');

    const { Popup } = await load('scripts/popup.js');
    const { backupUserData } = await load('scripts/user.js');
    const toastrCalls = recordToastr(window);

    const poll2Entered = Promise.withResolvers();
    const poll2Release = Promise.withResolvers();
    const poll3Entered = Promise.withResolvers();
    const poll3Release = Promise.withResolvers();

    const cancelledJobIds = [];
    const savedJobIds = [];
    const discardedJobIds = [];
    let pollCount = 0;

    const baseInvoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args, ...rest) => {
        switch (command) {
            case 'start_export_user_backup_archive':
                return { job_id: 'backup-job-cancel', includes_secrets: true };
            case 'get_data_archive_job_status':
                expect(args?.job_id).toBe('backup-job-cancel');
                pollCount += 1;
                if (pollCount === 1) {
                    return {
                        job_id: 'backup-job-cancel',
                        kind: 'export',
                        state: 'running',
                        stage: 'archiving',
                        progress_percent: 40,
                        message: 'Packing chats',
                    };
                }
                if (pollCount === 2) {
                    poll2Entered.resolve();
                    await poll2Release.promise;
                    return {
                        job_id: 'backup-job-cancel',
                        kind: 'export',
                        state: 'running',
                        stage: 'archiving',
                        progress_percent: 42,
                        message: 'Stopping archive stream',
                    };
                }
                poll3Entered.resolve();
                await poll3Release.promise;
                return {
                    job_id: 'backup-job-cancel',
                    kind: 'export',
                    state: 'cancelled',
                    stage: 'cancelled',
                    progress_percent: 42,
                    message: 'Backup cancelled',
                };
            case 'cancel_data_archive_job':
                cancelledJobIds.push(args?.job_id);
                return undefined;
            case 'discard_export_data_archive':
                discardedJobIds.push(args?.job_id);
                return undefined;
            case 'save_export_data_archive':
                savedJobIds.push(args?.job_id);
                return { delivered: true };
            default:
                return baseInvoke(command, args, ...rest);
        }
    };

    const callback = rs.fn();
    const backupDone = backupUserData('default-user', callback);

    await poll2Entered.promise;
    const popup = Popup.util.popups.at(-1);
    expect(popup).toBeTruthy();
    expect(popup.dlg.open).toBe(true);
    const statusNode = popup.dlg.querySelector('[role="status"][aria-live="polite"]');
    expect(statusNode?.textContent).toBe('archiving | 40.0% | Packing chats');

    popup.cancelButton.click();
    expect(cancelledJobIds).toEqual(['backup-job-cancel']);
    expect(popup.cancelButton.disabled).toBe(true);
    expect(statusNode?.textContent).toBe('Cancellation requested...');
    expect(popup.dlg.open).toBe(true);

    // Duplicate cancel via Escape must stay ignored while cancellation is in progress.
    popup.dlg.dispatchEvent(new window.Event('cancel', { cancelable: true }));
    await Promise.resolve();
    expect(cancelledJobIds).toEqual(['backup-job-cancel']);
    expect(popup.dlg.open).toBe(true);

    poll2Release.resolve();
    await poll3Entered.promise;
    expect(statusNode?.textContent).toBe('Cancellation requested...');
    expect(popup.dlg.open).toBe(true);

    poll3Release.resolve();
    await backupDone;

    expect(popup.dlg.isConnected).toBe(false);
    expect(savedJobIds).toEqual([]);
    expect(discardedJobIds).toEqual([]);
    expect(toastrCalls.info).toEqual([['User backup cancelled.', 'Backup Cancelled']]);
    expect(toastrCalls.warning).toEqual([]);
    expect(toastrCalls.success).toEqual([]);
    expect(toastrCalls.error).toEqual([]);
    expect(callback).toHaveBeenCalledTimes(1);
});

test('backupUserData discards the export job, closes the popup, skips save, shows error toast, and runs callback when status polling rejects', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');

    const { Popup } = await load('scripts/popup.js');
    const { backupUserData } = await load('scripts/user.js');
    const toastrCalls = recordToastr(window);

    const poll2Entered = Promise.withResolvers();
    const poll2Release = Promise.withResolvers();

    const savedJobIds = [];
    const discardedJobIds = [];
    let pollCount = 0;

    const baseInvoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args, ...rest) => {
        switch (command) {
            case 'start_export_user_backup_archive':
                return { job_id: 'backup-job-abandoned', includes_secrets: true };
            case 'get_data_archive_job_status':
                expect(args?.job_id).toBe('backup-job-abandoned');
                pollCount += 1;
                if (pollCount === 1) {
                    return {
                        job_id: 'backup-job-abandoned',
                        kind: 'export',
                        state: 'running',
                        stage: 'archiving',
                        progress_percent: 55,
                        message: 'Packing chats',
                    };
                }
                poll2Entered.resolve();
                await poll2Release.promise;
                throw new Error('Status poll channel disconnected');
            case 'save_export_data_archive':
                savedJobIds.push(args?.job_id);
                return { delivered: true };
            case 'discard_export_data_archive':
                discardedJobIds.push(args?.job_id);
                return undefined;
            default:
                return baseInvoke(command, args, ...rest);
        }
    };

    const callback = rs.fn();
    const backupDone = backupUserData('default-user', callback);

    await poll2Entered.promise;
    const popup = Popup.util.popups.at(-1);
    expect(popup).toBeTruthy();
    expect(popup.dlg.open).toBe(true);
    const statusNode = popup.dlg.querySelector('[role="status"][aria-live="polite"]');
    expect(statusNode?.textContent).toBe('archiving | 55.0% | Packing chats');

    poll2Release.resolve();
    await backupDone;

    expect(popup.dlg.isConnected).toBe(false);
    expect(discardedJobIds).toEqual(['backup-job-abandoned']);
    expect(savedJobIds).toEqual([]);
    expect(toastrCalls.error).toEqual([['Status poll channel disconnected', 'Failed to backup user data']]);
    expect(toastrCalls.info).toEqual([]);
    expect(toastrCalls.warning).toEqual([]);
    expect(toastrCalls.success).toEqual([]);
    expect(callback).toHaveBeenCalledTimes(1);
});

test('backupUserData discards an unclaimed completed job when save_export_data_archive rejects', async () => {
    const { window, load, startHost, close } = await createFrontend();
    onTestFinished(close);
    await startHost();
    await load('script.js');

    const { Popup } = await load('scripts/popup.js');
    const { backupUserData } = await load('scripts/user.js');
    const toastrCalls = recordToastr(window);

    const savedJobIds = [];
    const discardedJobIds = [];

    const baseInvoke = window.__TAURI_INTERNALS__.invoke;
    window.__TAURI_INTERNALS__.invoke = async (command, args, ...rest) => {
        switch (command) {
            case 'start_export_user_backup_archive':
                return { job_id: 'backup-job-save-failed', includes_secrets: true };
            case 'get_data_archive_job_status':
                expect(args?.job_id).toBe('backup-job-save-failed');
                return {
                    job_id: 'backup-job-save-failed',
                    kind: 'export',
                    state: 'completed',
                    stage: 'completed',
                    progress_percent: 100,
                    message: 'Backup complete',
                };
            case 'save_export_data_archive':
                savedJobIds.push(args?.job_id);
                throw new Error('Save dialog transport failed');
            case 'discard_export_data_archive':
                discardedJobIds.push(args?.job_id);
                return undefined;
            default:
                return baseInvoke(command, args, ...rest);
        }
    };

    const callback = rs.fn();
    await backupUserData('default-user', callback);

    expect(Popup.util.popups).toEqual([]);
    expect(savedJobIds).toEqual(['backup-job-save-failed']);
    expect(discardedJobIds).toEqual(['backup-job-save-failed']);
    expect(toastrCalls.error).toEqual([['Save dialog transport failed', 'Failed to backup user data']]);
    expect(toastrCalls.info).toEqual([]);
    expect(toastrCalls.warning).toEqual([]);
    expect(toastrCalls.success).toEqual([]);
    expect(callback).toHaveBeenCalledTimes(1);
});
