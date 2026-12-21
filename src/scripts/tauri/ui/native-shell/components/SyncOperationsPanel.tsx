import { useState, type FormEvent } from 'react';
import { toErrorMessage } from '../store/storeHelpers.ts';
import type {
    LanSyncDeviceSummary, NativeShellState, NativeShellStore, TtSyncServerSummary,
} from '../types.ts';
import {
    classifyLanPullMode, describeLanSyncConfirmation, describeTtMirrorConfirmation,
    formatLanPullUnverifiedError, formatSyncTimestamp, runSyncAndReload,
    type SyncConfirmationDescriptor,
} from './syncOperationsHelpers.ts';

export type SyncOperationsPanelProps = {
    state: NativeShellState;
    store: NativeShellStore;
};

type TtSyncModeValue = 'Incremental' | 'Mirror';
type PendingMirrorSync = { server: TtSyncServerSummary; direction: 'pull' | 'push' };
type PendingLanSync = { device: LanSyncDeviceSummary; kind: 'mirror_pull' | 'remote_push' };

function SyncConfirmationBanner({
    descriptor, disabled, onConfirm, onCancel,
}: {
    descriptor: SyncConfirmationDescriptor;
    disabled: boolean;
    onConfirm: () => void;
    onCancel: () => void;
}) {
    return (
        <div className="tt-ns-alert-inline is-danger" role="group" aria-label={descriptor.ariaLabel}>
            <div className="tt-ns-row-between" style={{ gap: '8px', flexWrap: 'wrap' }}>
                <span>
                    {descriptor.titlePrefix} <strong>{descriptor.targetName}</strong> ({descriptor.targetId}): {descriptor.description}
                </span>
                <div className="tt-ns-row">
                    <button type="button" className="tt-ns-btn is-sm is-danger" disabled={disabled} onClick={onConfirm}>
                        {descriptor.confirmLabel}
                    </button>
                    <button type="button" className="tt-ns-btn is-sm" disabled={disabled} onClick={onCancel}>
                        Cancel
                    </button>
                </div>
            </div>
        </div>
    );
}

type SyncRowActionsProps = {
    itemId: string;
    busyKey: string | null;
    confirming: boolean;
    onPull: () => void;
    onPush: () => void;
    onRequestRemove: () => void;
    onConfirmRemove: () => void;
    onCancelRemove: () => void;
};

function SyncRowActions({
    itemId, busyKey, confirming, onPull, onPush, onRequestRemove, onConfirmRemove, onCancelRemove,
}: SyncRowActionsProps) {
    const disabled = busyKey !== null;
    return (
        <div className="tt-ns-row">
            <button type="button" className="tt-ns-btn is-sm is-primary" disabled={disabled} onClick={onPull}>
                {busyKey === `pull:${itemId}` ? 'Pulling…' : 'Pull'}
            </button>
            <button type="button" className="tt-ns-btn is-sm" disabled={disabled} onClick={onPush}>
                {busyKey === `push:${itemId}` ? 'Pushing…' : 'Push'}
            </button>
            {confirming ? (
                <>
                    <button type="button" className="tt-ns-btn is-sm is-danger" disabled={disabled} onClick={onConfirmRemove}>
                        {busyKey === `remove:${itemId}` ? 'Removing…' : 'Confirm Remove'}
                    </button>
                    <button type="button" className="tt-ns-btn is-sm" disabled={disabled} onClick={onCancelRemove}>
                        Cancel
                    </button>
                </>
            ) : (
                <button type="button" className="tt-ns-btn is-sm is-danger" disabled={disabled} onClick={onRequestRemove}>
                    Remove
                </button>
            )}
        </div>
    );
}

export function SyncOperationsPanel({ state, store }: SyncOperationsPanelProps) {
    const { syncStatus } = state;
    const ttServers: readonly TtSyncServerSummary[] = syncStatus.ttSyncServers ?? [];
    const lanDevices: readonly LanSyncDeviceSummary[] = syncStatus.lanDevices ?? [];
    const effectiveLanMode = syncStatus.syncMode?.trim() || 'Unknown';

    const [ttPairUri, setTtPairUri] = useState('');
    const [ttMode, setTtMode] = useState<TtSyncModeValue>(
        () => (syncStatus.syncMode === 'Mirror' ? 'Mirror' : 'Incremental'),
    );
    const [ttBusy, setTtBusy] = useState<string | null>(null);
    const [ttError, setTtError] = useState<string | null>(null);
    const [ttNotice, setTtNotice] = useState<string | null>(null);
    const [confirmRemoveTtId, setConfirmRemoveTtId] = useState<string | null>(null);
    const [pendingMirrorSync, setPendingMirrorSync] = useState<PendingMirrorSync | null>(null);

    const [lanPairUri, setLanPairUri] = useState('');
    const [lanBusy, setLanBusy] = useState<string | null>(null);
    const [lanError, setLanError] = useState<string | null>(null);
    const [lanNotice, setLanNotice] = useState<string | null>(null);
    const [confirmRemoveLanId, setConfirmRemoveLanId] = useState<string | null>(null);
    const [pendingLanSync, setPendingLanSync] = useState<PendingLanSync | null>(null);

    const handlePairTtSync = async (event: FormEvent<HTMLFormElement>) => {
        event.preventDefault();
        const trimmedUri = ttPairUri.trim();
        if (!trimmedUri) { setTtError('Enter a TT-Sync pair URI first.'); setTtNotice(null); return; }
        setTtBusy('pair'); setTtError(null); setTtNotice(null);
        try {
            const pairedId = await store.client.pairTtSyncServer(trimmedUri);
            setTtPairUri('');
            await store.refreshSyncStatus();
            setTtNotice(`Paired TT-Sync server "${pairedId || trimmedUri}".`);
        } catch (err) { setTtError(toErrorMessage(err)); } finally { setTtBusy(null); }
    };

    const handleRunTtSync = async (server: TtSyncServerSummary, direction: 'pull' | 'push', mode: TtSyncModeValue) => {
        setPendingMirrorSync(null);
        setTtBusy(`${direction}:${server.serverDeviceId}`); setTtError(null); setTtNotice(null);
        try {
            const outcome = await runSyncAndReload(store, 'TT-Sync', direction, server.serverDeviceId, () =>
                store.client.runTtSync({ direction, serverDeviceId: server.serverDeviceId, mode }),
            );
            if (outcome.ok) setTtNotice(outcome.notice);
            else setTtError(outcome.error);
        } catch (err) { setTtError(toErrorMessage(err)); } finally { setTtBusy(null); }
    };

    const handleRequestTtSync = (server: TtSyncServerSummary, direction: 'pull' | 'push') => {
        setConfirmRemoveTtId(null);
        if (ttMode === 'Mirror') { setPendingMirrorSync({ server, direction }); return; }
        setPendingMirrorSync(null);
        void handleRunTtSync(server, direction, 'Incremental');
    };

    const handleConfirmRemoveTt = async (server: TtSyncServerSummary) => {
        setPendingMirrorSync(null);
        setTtBusy(`remove:${server.serverDeviceId}`); setTtError(null); setTtNotice(null);
        try {
            await store.client.removeTtSyncServer(server.serverDeviceId);
            setConfirmRemoveTtId(null);
            await store.refreshSyncStatus();
            setTtNotice(`Removed TT-Sync server "${server.serverDeviceName || server.serverDeviceId}".`);
        } catch (err) { setTtError(toErrorMessage(err)); } finally { setTtBusy(null); }
    };

    const handleToggleLanServer = async () => {
        const nextRunning = !syncStatus.lanRunning;
        setPendingLanSync(null); setLanBusy('toggle'); setLanError(null); setLanNotice(null);
        try {
            await store.client.setLanSyncServerRunning(nextRunning);
            await store.refreshSyncStatus();
            setLanNotice(nextRunning ? 'LAN Sync server started.' : 'LAN Sync server stopped.');
        } catch (err) { setLanError(toErrorMessage(err)); } finally { setLanBusy(null); }
    };

    const handlePairLanPeer = async (event: FormEvent<HTMLFormElement>) => {
        event.preventDefault();
        const trimmedUri = lanPairUri.trim();
        if (!trimmedUri) { setLanError('Enter a LAN peer pair URI first.'); setLanNotice(null); return; }
        setPendingLanSync(null); setLanBusy('pair'); setLanError(null); setLanNotice(null);
        try {
            const deviceId = await store.client.pairLanSync(trimmedUri);
            setLanPairUri('');
            await store.refreshSyncStatus();
            setLanNotice(`Paired LAN peer "${deviceId || trimmedUri}".`);
        } catch (err) { setLanError(toErrorMessage(err)); } finally { setLanBusy(null); }
    };

    const handleRunLanSync = async (device: LanSyncDeviceSummary, direction: 'pull' | 'push') => {
        setPendingLanSync(null);
        setLanBusy(`${direction}:${device.deviceId}`); setLanError(null); setLanNotice(null);
        try {
            const outcome = await runSyncAndReload(store, 'LAN Sync', direction, device.deviceId, () =>
                store.client.runLanSync({ direction, deviceId: device.deviceId }),
            );
            if (outcome.ok) setLanNotice(outcome.notice);
            else setLanError(outcome.error);
        } catch (err) { setLanError(toErrorMessage(err)); } finally { setLanBusy(null); }
    };

    const handleRequestLanSync = async (device: LanSyncDeviceSummary, direction: 'pull' | 'push') => {
        setConfirmRemoveLanId(null); setLanError(null); setLanNotice(null);
        if (direction === 'push') {
            setPendingLanSync({ device, kind: 'remote_push' });
            return;
        }
        setPendingLanSync(null);
        setLanBusy(`pull:${device.deviceId}`);
        let refreshErr: string | null = null;
        try { await store.refreshSyncStatus(); } catch (err) { refreshErr = toErrorMessage(err); }
        if (refreshErr !== null) {
            setLanBusy(null);
            setLanError(formatLanPullUnverifiedError(refreshErr));
            return;
        }
        const modeCheck = classifyLanPullMode(store.getSnapshot().syncStatus);
        if (modeCheck.kind === 'unverified') {
            setLanBusy(null);
            setLanError(formatLanPullUnverifiedError(modeCheck.reason));
            return;
        }
        if (modeCheck.kind === 'mirror') {
            setLanBusy(null);
            setPendingLanSync({ device, kind: 'mirror_pull' });
            return;
        }
        await handleRunLanSync(device, 'pull');
    };

    const handleConfirmRemoveLan = async (device: LanSyncDeviceSummary) => {
        setPendingLanSync(null);
        setLanBusy(`remove:${device.deviceId}`); setLanError(null); setLanNotice(null);
        try {
            await store.client.removeLanDevice(device.deviceId);
            setConfirmRemoveLanId(null);
            await store.refreshSyncStatus();
            setLanNotice(`Removed LAN device "${device.deviceName || device.deviceId}".`);
        } catch (err) { setLanError(toErrorMessage(err)); } finally { setLanBusy(null); }
    };

    return (
        <>
            <section className="tt-ns-card" aria-label="TT-Sync v2 Cloud and Relay">
                <div className="tt-ns-card-header">
                    <div className="tt-ns-row">
                        <h2 className="tt-ns-card-title">TT-Sync v2 Cloud / Relay</h2>
                        <span className={`tt-ns-pill ${ttServers.length > 0 ? 'is-success' : 'is-warning'}`}>
                            {ttServers.length} paired
                        </span>
                    </div>
                    <span className="tt-ns-pill is-accent">Mode: {ttMode}</span>
                </div>

                {ttError ? <div className="tt-ns-alert-inline is-danger" role="alert">{ttError}</div> : null}
                {ttNotice ? <div className="tt-ns-alert-inline" role="status" aria-live="polite">{ttNotice}</div> : null}

                <form className="tt-ns-field" onSubmit={(event) => { void handlePairTtSync(event); }}>
                    <div className="tt-ns-grid-2">
                        <div className="tt-ns-field">
                            <label htmlFor="tt-sync-pair-uri" className="tt-ns-field-label">TT-Sync Pair URI</label>
                            <input
                                id="tt-sync-pair-uri" className="tt-ns-input"
                                placeholder="ttsync://relay.example.com/pair?token=…"
                                value={ttPairUri} disabled={ttBusy !== null}
                                onChange={(e) => setTtPairUri(e.target.value)}
                            />
                        </div>
                        <div className="tt-ns-field">
                            <label htmlFor="tt-sync-mode" className="tt-ns-field-label">Sync Mode</label>
                            <select
                                id="tt-sync-mode" className="tt-ns-select"
                                value={ttMode} disabled={ttBusy !== null}
                                onChange={(e) => {
                                    const nextMode: TtSyncModeValue = e.target.value === 'Mirror' ? 'Mirror' : 'Incremental';
                                    setTtMode(nextMode);
                                    if (nextMode !== 'Mirror') setPendingMirrorSync(null);
                                }}
                            >
                                <option value="Incremental">Incremental</option>
                                <option value="Mirror">Mirror</option>
                            </select>
                        </div>
                    </div>
                    <div className="tt-ns-row" style={{ justifyContent: 'flex-end' }}>
                        <button type="submit" className="tt-ns-btn is-primary is-sm" disabled={ttBusy !== null}>
                            {ttBusy === 'pair' ? 'Pairing…' : 'Pair TT-Sync Server'}
                        </button>
                    </div>
                </form>

                {ttServers.length > 0 ? (
                    <ul className="tt-ns-list" aria-label="Configured TT-Sync servers">
                        {ttServers.map((srv) => (
                            <li key={srv.serverDeviceId} className="tt-ns-audit-entry" data-tt-sync-server={srv.serverDeviceId}>
                                <div className="tt-ns-row-between">
                                    <div className="tt-ns-row">
                                        <span className="tt-ns-item-title">{srv.serverDeviceName || srv.serverDeviceId}</span>
                                        <span className="tt-ns-pill">{srv.serverDeviceId}</span>
                                    </div>
                                    <SyncRowActions
                                        itemId={srv.serverDeviceId} busyKey={ttBusy}
                                        confirming={confirmRemoveTtId === srv.serverDeviceId}
                                        onPull={() => handleRequestTtSync(srv, 'pull')}
                                        onPush={() => handleRequestTtSync(srv, 'push')}
                                        onRequestRemove={() => { setPendingMirrorSync(null); setConfirmRemoveTtId(srv.serverDeviceId); }}
                                        onConfirmRemove={() => { void handleConfirmRemoveTt(srv); }}
                                        onCancelRemove={() => setConfirmRemoveTtId(null)}
                                    />
                                </div>
                                {pendingMirrorSync?.server.serverDeviceId === srv.serverDeviceId ? (
                                    <SyncConfirmationBanner
                                        descriptor={describeTtMirrorConfirmation(srv, pendingMirrorSync.direction)}
                                        disabled={ttBusy !== null}
                                        onConfirm={() => { void handleRunTtSync(srv, pendingMirrorSync.direction, 'Mirror'); }}
                                        onCancel={() => setPendingMirrorSync(null)}
                                    />
                                ) : null}
                                <span className="tt-ns-kv-val">{srv.baseUrl || 'No server URL recorded'}</span>
                                <span className="tt-ns-item-sub">Last sync: {formatSyncTimestamp(srv.lastSyncMs)}</span>
                            </li>
                        ))}
                    </ul>
                ) : (
                    <p className="tt-ns-item-sub">
                        No TT-Sync v2 servers paired yet. Enter a pair URI above to connect a relay.
                    </p>
                )}
            </section>

            <section className="tt-ns-card" aria-label="LAN Sync Operations">
                <div className="tt-ns-card-header">
                    <div className="tt-ns-row">
                        <h2 className="tt-ns-card-title">LAN Sync Peers</h2>
                        <span className={`tt-ns-pill ${syncStatus.lanRunning ? 'is-success' : ''}`.trim()}>
                            {syncStatus.lanRunning ? 'Server Running' : 'Server Stopped'}
                        </span>
                        <span className="tt-ns-pill">{lanDevices.length} devices</span>
                        <span className="tt-ns-pill is-accent">Mode: {effectiveLanMode}</span>
                    </div>
                    <button
                        type="button"
                        className={`tt-ns-btn is-sm${syncStatus.lanRunning ? '' : ' is-primary'}`}
                        disabled={lanBusy !== null}
                        onClick={() => { void handleToggleLanServer(); }}
                    >
                        {lanBusy === 'toggle' ? 'Updating…' : (syncStatus.lanRunning ? 'Stop LAN Server' : 'Start LAN Server')}
                    </button>
                </div>

                {lanError ? <div className="tt-ns-alert-inline is-danger" role="alert">{lanError}</div> : null}
                {lanNotice ? <div className="tt-ns-alert-inline" role="status" aria-live="polite">{lanNotice}</div> : null}

                <form className="tt-ns-field" onSubmit={(event) => { void handlePairLanPeer(event); }}>
                    <label htmlFor="tt-lan-pair-uri" className="tt-ns-field-label">LAN Peer Pair URI</label>
                    <div className="tt-ns-row">
                        <input
                            id="tt-lan-pair-uri" className="tt-ns-input" style={{ flex: 1 }}
                            placeholder="ttlan://192.168.1.50:18443/pair?code=…"
                            value={lanPairUri} disabled={lanBusy !== null}
                            onChange={(e) => setLanPairUri(e.target.value)}
                        />
                        <button type="submit" className="tt-ns-btn is-primary is-sm" disabled={lanBusy !== null}>
                            {lanBusy === 'pair' ? 'Pairing…' : 'Pair LAN Peer'}
                        </button>
                    </div>
                </form>

                {lanDevices.length > 0 ? (
                    <ul className="tt-ns-list" aria-label="Paired LAN devices">
                        {lanDevices.map((dev) => (
                            <li key={dev.deviceId} className="tt-ns-audit-entry" data-tt-lan-device={dev.deviceId}>
                                <div className="tt-ns-row-between">
                                    <div className="tt-ns-row">
                                        <span className="tt-ns-item-title">{dev.deviceName || dev.deviceId}</span>
                                        <span className="tt-ns-pill">{dev.deviceId}</span>
                                    </div>
                                    <SyncRowActions
                                        itemId={dev.deviceId} busyKey={lanBusy}
                                        confirming={confirmRemoveLanId === dev.deviceId}
                                        onPull={() => { void handleRequestLanSync(dev, 'pull'); }}
                                        onPush={() => { void handleRequestLanSync(dev, 'push'); }}
                                        onRequestRemove={() => { setPendingLanSync(null); setConfirmRemoveLanId(dev.deviceId); }}
                                        onConfirmRemove={() => { void handleConfirmRemoveLan(dev); }}
                                        onCancelRemove={() => setConfirmRemoveLanId(null)}
                                    />
                                </div>
                                {pendingLanSync?.device.deviceId === dev.deviceId ? (
                                    <SyncConfirmationBanner
                                        descriptor={describeLanSyncConfirmation(dev, pendingLanSync.kind)}
                                        disabled={lanBusy !== null}
                                        onConfirm={() => {
                                            void handleRunLanSync(dev, pendingLanSync.kind === 'mirror_pull' ? 'pull' : 'push');
                                        }}
                                        onCancel={() => setPendingLanSync(null)}
                                    />
                                ) : null}
                                <span className="tt-ns-kv-val">{dev.lastKnownAddress ?? 'Address unknown'}</span>
                                <span className="tt-ns-item-sub">Last sync: {formatSyncTimestamp(dev.lastSyncMs)}</span>
                            </li>
                        ))}
                    </ul>
                ) : (
                    <p className="tt-ns-item-sub">
                        No LAN peers paired yet. Pair a peer URI above to sync directly on your local network.
                    </p>
                )}
            </section>
        </>
    );
}
