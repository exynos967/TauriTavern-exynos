import { toErrorMessage } from '../store/storeHelpers.ts';
import type {
    LanSyncDeviceSummary, NativeShellStore, NativeSyncStatus, SyncActionResult, TtSyncServerSummary,
} from '../types.ts';

export type LanPullModeClassification =
    | { kind: 'incremental' }
    | { kind: 'mirror' }
    | { kind: 'unverified'; reason: string };

export type SyncConfirmationDescriptor = {
    ariaLabel: string;
    titlePrefix: string;
    targetName: string;
    targetId: string;
    description: string;
    confirmLabel: string;
};

const LAN_GET_STATUS_ERROR_RE = /lan_get_status/iu;

export function formatSyncTimestamp(ms: number | null): string {
    if (ms === null) return 'Never';
    try { return new Date(ms).toLocaleString(); } catch { return String(ms); }
}

export function formatSyncResult(label: string, direction: 'pull' | 'push', result: SyncActionResult): string {
    const verb = direction === 'pull' ? 'Pull' : 'Push';
    const base = result.status === 'remote_request_accepted'
        ? `${label} ${verb} accepted by remote`
        : `${label} ${verb} completed`;
    const stats = `${result.filesTotal} files, ${result.bytesTotal} B${result.filesDeleted > 0 ? `, ${result.filesDeleted} deleted` : ''}`;
    return result.message ? `${base} (${stats}): ${result.message}` : `${base} (${stats}).`;
}

export function formatRefreshFailureAlert(failures: string[]): string {
    return `Sync completed, but local workspace refresh failed: ${failures.join('; ')}. Reload manually to inspect latest state.`;
}

export function formatLanPullUnverifiedError(reason: string): string {
    return `Unable to verify effective LAN sync mode (${reason}). LAN Pull was aborted to avoid unintended Mirror overwrite.`;
}

export function classifyLanPullMode(status: NativeSyncStatus): LanPullModeClassification {
    const queryError = status.queryError?.trim() ?? '';
    if (queryError && LAN_GET_STATUS_ERROR_RE.test(queryError)) {
        return { kind: 'unverified', reason: queryError };
    }
    if (status.syncMode === null || !status.syncMode.trim()) {
        return {
            kind: 'unverified',
            reason: queryError || 'Backend did not report effective LAN sync mode',
        };
    }
    const normalized = status.syncMode.trim().toLowerCase();
    if (normalized === 'incremental') return { kind: 'incremental' };
    if (normalized === 'mirror') return { kind: 'mirror' };
    return {
        kind: 'unverified',
        reason: `Unrecognized LAN sync mode "${status.syncMode}"`,
    };
}

export function describeTtMirrorConfirmation(
    server: TtSyncServerSummary,
    direction: 'pull' | 'push',
): SyncConfirmationDescriptor {
    return {
        ariaLabel: 'Confirm Mirror Sync',
        titlePrefix: direction === 'pull' ? 'Mirror Pull from' : 'Mirror Push to',
        targetName: server.serverDeviceName || server.serverDeviceId,
        targetId: server.serverDeviceId,
        description: `exact Mirror mode will overwrite or delete divergent data on the ${direction === 'pull' ? 'local workspace' : 'remote server'}.`,
        confirmLabel: direction === 'pull' ? 'Confirm Mirror Pull' : 'Confirm Mirror Push',
    };
}

export function describeLanSyncConfirmation(
    device: LanSyncDeviceSummary,
    kind: 'mirror_pull' | 'remote_push',
): SyncConfirmationDescriptor {
    return {
        ariaLabel: kind === 'mirror_pull' ? 'Confirm LAN Mirror Pull' : 'Confirm LAN Push',
        titlePrefix: kind === 'mirror_pull' ? 'LAN Mirror Pull from' : 'LAN Push (Remote Pull Request) to',
        targetName: device.deviceName || device.deviceId,
        targetId: device.deviceId,
        description: kind === 'mirror_pull'
            ? 'exact Mirror mode will overwrite or delete divergent local workspace data.'
            : 'Sends a remote pull request; the peer will apply its own effective sync mode (which may be Mirror) with exact overwrite policy to its workspace.',
        confirmLabel: kind === 'mirror_pull' ? 'Confirm LAN Mirror Pull' : 'Confirm LAN Push',
    };
}

async function runRefreshStep(label: string, fn: () => Promise<void>, failures: string[]): Promise<void> {
    try {
        await fn();
    } catch (err) {
        failures.push(`${label}: ${toErrorMessage(err)}`);
    }
}

function deduplicateFailures(failures: string[]): string[] {
    const seen = new Set<string>();
    const unique: string[] = [];
    for (const raw of failures) {
        const trimmed = raw.trim();
        if (!trimmed || seen.has(trimmed)) continue;
        seen.add(trimmed);
        unique.push(trimmed);
    }
    return unique;
}

export async function reloadWorkspaceAfterSync(store: NativeShellStore, direction: 'pull' | 'push'): Promise<string[]> {
    const failures: string[] = [];
    if (direction === 'pull') {
        await runRefreshStep('bootstrap', async () => {
            await store.bootstrap({ force: true });
            const snap = store.getSnapshot();
            if (snap.bootstrapStatus === 'failed') {
                throw new Error(snap.error ?? 'Workspace bootstrap failed');
            }
            if (snap.bootstrapStatus === 'degraded' && snap.bootstrapWarnings.length > 0) {
                failures.push(`bootstrap degraded: ${snap.bootstrapWarnings.join('; ')}`);
            }
        }, failures);
        await Promise.all([
            runRefreshStep('characters', () => store.refreshCharactersAndSelect(), failures),
            runRefreshStep('worldBooks', () => store.loadWorldBooks(), failures),
            runRefreshStep('presets', () => store.loadPresets(), failures),
            runRefreshStep('llmConnections', () => store.refreshLlmConnections(), failures),
            runRefreshStep('agentAndMcp', () => store.refreshAgentAndMcp({ strict: true }), failures),
        ]);
        await runRefreshStep('activeChat', () => store.refreshActiveChat(), failures);
    }
    await runRefreshStep('syncStatus', async () => {
        await store.refreshSyncStatus();
        const queryError = store.getSnapshot().syncStatus.queryError?.trim();
        if (queryError) throw new Error(queryError);
    }, failures);
    return deduplicateFailures(failures);
}

export async function runSyncAndReload(
    store: NativeShellStore,
    label: string,
    direction: 'pull' | 'push',
    targetId: string,
    exec: () => Promise<SyncActionResult>,
): Promise<{ ok: true; notice: string } | { ok: false; error: string }> {
    const result = await exec();
    if (result.status === 'failed') {
        await store.refreshSyncStatus().catch(() => {});
        return {
            ok: false,
            error: result.message ?? `${label} ${direction} failed (${result.jobId || targetId}).`,
        };
    }
    const refreshFailures = await reloadWorkspaceAfterSync(store, direction);
    if (refreshFailures.length > 0) {
        return { ok: false, error: formatRefreshFailureAlert(refreshFailures) };
    }
    return { ok: true, notice: formatSyncResult(label, direction, result) };
}
