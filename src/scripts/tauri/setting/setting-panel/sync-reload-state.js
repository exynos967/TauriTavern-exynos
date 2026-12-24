// @ts-check

import { suppressLifecycleFlushForReload } from '../../../../tauri/main/services/lifecycle/lifecycle-flush-service.js';
import { syncFailureRequiresReload } from './sync-job-events.js';

export function createSyncReloadState() {
    let pendingPullDepth = 0;
    let remotePullPending = false;
    let reloadCommitted = false;
    /** @type {Set<() => void>} */
    const prepareForReloadCallbacks = new Set();

    const isSyncReloadPending = () => pendingPullDepth > 0 || remotePullPending || reloadCommitted;
    const isSyncReloadCommitted = () => reloadCommitted;

    /**
     * @template {{ result?: { status?: string } }} Report
     * @param {() => Promise<Report>} runPull
     */
    async function withPendingSyncPullReload(runPull) {
        pendingPullDepth += 1;
        try {
            const report = await runPull();
            const result = report?.result;
            if (result?.status === 'completed' || syncFailureRequiresReload(result)) {
                markSyncReloadCommitted();
            }
            return report;
        } finally {
            pendingPullDepth -= 1;
        }
    }

    /** @param {boolean} pending */
    const setRemoteSyncReloadPending = pending => {
        remotePullPending = Boolean(pending);
    };

    function markSyncReloadCommitted() {
        reloadCommitted = true;
        remotePullPending = false;
    }

    /** @param {() => void} fn */
    const registerSyncReloadPreparer = fn => {
        if (typeof fn !== 'function') {
            throw new TypeError('Sync reload preparer must be a function');
        }
        prepareForReloadCallbacks.add(fn);
        return () => prepareForReloadCallbacks.delete(fn);
    };

    /** @param {() => unknown} [reloadFn] */
    const prepareAndReloadAfterSync = (reloadFn = () => window.location.reload()) => {
        markSyncReloadCommitted();
        for (const prepare of prepareForReloadCallbacks) {
            try {
                prepare();
            } catch (error) {
                console.error('Failed to prepare for sync reload:', error);
            }
        }
        suppressLifecycleFlushForReload();
        return reloadFn();
    };

    const resetSyncReloadStateForTests = () => {
        pendingPullDepth = 0;
        remotePullPending = false;
        reloadCommitted = false;
        prepareForReloadCallbacks.clear();
    };

    return {
        isSyncReloadPending,
        isSyncReloadCommitted,
        withPendingSyncPullReload,
        setRemoteSyncReloadPending,
        markSyncReloadCommitted,
        registerSyncReloadPreparer,
        prepareAndReloadAfterSync,
        resetSyncReloadStateForTests,
    };
}

export const {
    isSyncReloadPending,
    isSyncReloadCommitted,
    withPendingSyncPullReload,
    setRemoteSyncReloadPending,
    markSyncReloadCommitted,
    registerSyncReloadPreparer,
    prepareAndReloadAfterSync,
    resetSyncReloadStateForTests,
} = createSyncReloadState();
