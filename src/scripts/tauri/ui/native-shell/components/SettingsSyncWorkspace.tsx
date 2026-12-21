import type { NativeShellState, NativeShellStore } from '../types.ts';
import { SyncOperationsPanel } from './SyncOperationsPanel.tsx';

export type SettingsSyncWorkspaceProps = { state: NativeShellState; store: NativeShellStore };

function formatSyncTime(ms: number | null): string {
    if (ms === null) return 'Unknown';
    try { return new Date(ms).toLocaleString(); } catch { return String(ms); }
}

function formatLanEndpoint(address: string | null, port: number | null): string {
    if (!address && port === null) return 'Not bound';
    if (address && port !== null) return `${address}:${port}`;
    return address ?? `port ${port}`;
}

export function SettingsSyncWorkspace({ state, store }: SettingsSyncWorkspaceProps) {
    const { syncStatus, settings, commandAuditLog } = state;
    const latestCommand = commandAuditLog[commandAuditLog.length - 1] ?? null;

    return (
        <section className="tt-ns-split-detail" aria-label="Settings, Storage, and Sync Studio">
            <div className="tt-ns-card">
                <div className="tt-ns-card-header">
                    <h2 className="tt-ns-card-title">Appearance &amp; Native Shell</h2>
                    <span className={`tt-ns-pill ${state.mode === 'tauri' ? 'is-success' : 'is-info'}`}>
                        {state.mode === 'tauri' ? 'Tauri Native IPC' : 'Browser Preview'}
                    </span>
                </div>

                <div className="tt-ns-row-between">
                    <div className="tt-ns-row">
                        <button type="button" className={`tt-ns-btn${state.theme === 'dark' ? ' is-primary' : ''}`} aria-pressed={state.theme === 'dark'} onClick={() => store.setTheme('dark')}>
                            Obsidian Dark
                        </button>
                        <button type="button" className={`tt-ns-btn${state.theme === 'light' ? ' is-primary' : ''}`} aria-pressed={state.theme === 'light'} onClick={() => store.setTheme('light')}>
                            Warm Paper Light
                        </button>
                    </div>
                    <span className="tt-ns-pill is-accent">Native React 19 Entry (/index.html)</span>
                </div>

                <div className="tt-ns-grid-2">
                    <div className="tt-ns-field">
                        <label htmlFor="tt-settings-perf-profile" className="tt-ns-field-label">Performance Profile</label>
                        <select
                            id="tt-settings-perf-profile"
                            className="tt-ns-select"
                            value={settings.perfProfile}
                            onChange={(e) => { void store.updateSettings({ perfProfile: e.target.value }).catch(() => {}); }}
                        >
                            <option value="auto">Auto (Default)</option>
                            <option value="balanced">Balanced</option>
                            <option value="performance">High Performance</option>
                            <option value="low-memory">Low Memory</option>
                        </select>
                    </div>

                    <div className="tt-ns-field">
                        <span className="tt-ns-field-label">Native Runtime Toggles</span>
                        <div className="tt-ns-row">
                            <label htmlFor="tt-set-virtual" className="tt-ns-row">
                                <input
                                    id="tt-set-virtual"
                                    type="checkbox"
                                    checked={settings.chatVirtualizationEnabled}
                                    onChange={(e) => { void store.updateSettings({ chatVirtualizationEnabled: e.target.checked }).catch(() => {}); }}
                                />
                                <span className="tt-ns-field-label">Virtualized Chat</span>
                            </label>
                            <label htmlFor="tt-set-cold-swipes" className="tt-ns-row">
                                <input
                                    id="tt-set-cold-swipes"
                                    type="checkbox"
                                    checked={settings.coldSwipesEnabled}
                                    onChange={(e) => { void store.updateSettings({ coldSwipesEnabled: e.target.checked }).catch(() => {}); }}
                                />
                                <span className="tt-ns-field-label">Cold Swipes</span>
                            </label>
                            <label htmlFor="tt-set-notify" className="tt-ns-row">
                                <input
                                    id="tt-set-notify"
                                    type="checkbox"
                                    checked={settings.generationNotificationsEnabled}
                                    onChange={(e) => { void store.updateSettings({ generationNotificationsEnabled: e.target.checked }).catch(() => {}); }}
                                />
                                <span className="tt-ns-field-label">Notifications</span>
                            </label>
                        </div>
                    </div>
                </div>
            </div>

            <div className="tt-ns-card">
                <div className="tt-ns-card-header">
                    <h2 className="tt-ns-card-title">SQLite v8 Storage &amp; Sync Status</h2>
                    <div className="tt-ns-row">
                        <span className="tt-ns-pill is-accent">SQLite v8: presets + scripts + world_edges</span>
                        <span className="tt-ns-pill is-info">Unified vectors-v2.redb</span>
                        <span className="tt-ns-pill is-success">CanonicalMessage IR</span>
                    </div>
                </div>

                {syncStatus.queryError ? (
                    <div className="tt-ns-alert-inline is-danger" role="alert">
                        <strong>LAN sync status query error:</strong> {syncStatus.queryError}
                    </div>
                ) : null}

                <div className="tt-ns-grid-2">
                    <div className="tt-ns-kv-row">
                        <span className="tt-ns-kv-key">LAN Sync</span>
                        <span className={`tt-ns-pill ${syncStatus.queryError ? 'is-danger' : syncStatus.lanRunning ? 'is-success' : ''}`.trim()}>
                            {syncStatus.queryError ? 'Query Error' : syncStatus.lanRunning ? 'Running' : 'Stopped'}
                        </span>
                    </div>
                    <div className="tt-ns-kv-row">
                        <span className="tt-ns-kv-key">Device Name</span>
                        <span className="tt-ns-kv-val">{syncStatus.deviceName || 'Unnamed device'}</span>
                    </div>
                    <div className="tt-ns-kv-row">
                        <span className="tt-ns-kv-key">LAN Endpoint</span>
                        <span className="tt-ns-kv-val">{formatLanEndpoint(syncStatus.address, syncStatus.port)}</span>
                    </div>
                    <div className="tt-ns-kv-row">
                        <span className="tt-ns-kv-key">Sync Mode</span>
                        <span className="tt-ns-kv-val">{syncStatus.syncMode ?? 'None'}</span>
                    </div>
                    <div className="tt-ns-kv-row">
                        <span className="tt-ns-kv-key">Paired Devices</span>
                        <span className="tt-ns-kv-val">{syncStatus.pairedDevices}</span>
                    </div>
                    <div className="tt-ns-kv-row">
                        <span className="tt-ns-kv-key">TT-Sync Cloud</span>
                        <span className={`tt-ns-pill ${syncStatus.ttSyncConfigured ? 'is-success' : 'is-warning'}`}>
                            {syncStatus.ttSyncConfigured ? 'Configured' : 'Not Configured'}
                        </span>
                    </div>
                    <div className="tt-ns-kv-row">
                        <span className="tt-ns-kv-key">Last Sync</span>
                        <span className="tt-ns-kv-val">{formatSyncTime(syncStatus.lastSyncAtMs)}</span>
                    </div>
                </div>
            </div>

            <SyncOperationsPanel state={state} store={store} />

            <div className="tt-ns-card">
                <div className="tt-ns-card-header">
                    <h2 className="tt-ns-card-title">Direct Typed Command Control Status</h2>
                    <span className="tt-ns-pill is-success">Zero @tauritavern/app-use RPA Dependency</span>
                </div>

                <div className="tt-ns-grid-2">
                    <div className="tt-ns-kv-row">
                        <span className="tt-ns-kv-key">Executed Commands</span>
                        <span className="tt-ns-kv-val">{commandAuditLog.length}</span>
                    </div>
                    <div className="tt-ns-kv-row">
                        <span className="tt-ns-kv-key">Transport</span>
                        <span className="tt-ns-kv-val">Direct NativeShellCommandBus</span>
                    </div>
                </div>

                {latestCommand ? (
                    <div className="tt-ns-audit-entry">
                        <div className="tt-ns-row-between">
                            <span className="tt-ns-kv-key">{latestCommand.command}</span>
                            <span className={`tt-ns-pill ${latestCommand.ok ? 'is-success' : 'is-danger'}`}>
                                {latestCommand.ok ? 'OK' : 'Error'}
                            </span>
                        </div>
                        <span className="tt-ns-item-sub">{latestCommand.summary}</span>
                    </div>
                ) : (
                    <p className="tt-ns-item-sub">
                        Assistant commands execute directly against the typed store without DOM scraping or Playwright RPA.
                    </p>
                )}
            </div>
        </section>
    );
}
