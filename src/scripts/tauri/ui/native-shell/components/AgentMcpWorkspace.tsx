import { useState } from 'react';
import type { NativeShellState, NativeShellStore } from '../types.ts';

export type AgentMcpWorkspaceProps = { state: NativeShellState; store: NativeShellStore };

function formatTimestamp(ms: number): string {
    try { return new Date(ms).toLocaleString(); } catch { return String(ms); }
}

function statusPillClass(status: string): string {
    const normalized = status.toLowerCase();
    if (normalized === 'completed' || normalized === 'active' || normalized === 'running' || normalized === 'ready') return 'is-success';
    if (normalized === 'failed' || normalized === 'error') return 'is-danger';
    if (normalized === 'paused' || normalized === 'pending') return 'is-warning';
    return 'is-info';
}

export function AgentMcpWorkspace({ state, store }: AgentMcpWorkspaceProps) {
    const [refreshing, setRefreshing] = useState(false);
    const [togglingId, setTogglingId] = useState<string | null>(null);
    const [sessionBusyId, setSessionBusyId] = useState<string | null>(null);
    const [creatingSession, setCreatingSession] = useState(false);
    const [quickPrompt, setQuickPrompt] = useState('');

    const handleRefresh = () => {
        setRefreshing(true);
        void store.refreshAgentAndMcp().catch(() => {}).finally(() => setRefreshing(false));
    };

    const handleToggleMcp = (id: string, nextEnabled: boolean) => {
        setTogglingId(id);
        void store.toggleMcpServer(id, nextEnabled).catch(() => {}).finally(() => setTogglingId(null));
    };

    const handleCreateSession = () => {
        setCreatingSession(true);
        void store.createAgentSession().catch(() => {}).finally(() => setCreatingSession(false));
    };

    const handleRunSession = (sessionId: string) => {
        const prompt = quickPrompt.trim() || 'Summarize the current workspace state and active tasks.';
        setSessionBusyId(sessionId);
        void store.startAgentSessionRun(sessionId, prompt).catch(() => {}).finally(() => setSessionBusyId(null));
    };

    const activeMcpCount = state.mcpServers.filter((server) => server.enabled).length;

    return (
        <section className="tt-ns-split-detail" aria-label="Agent, MCP, and LLM Connections Studio">
            <div className="tt-ns-card">
                <div className="tt-ns-card-header">
                    <div className="tt-ns-row">
                        <h2 className="tt-ns-card-title">Agent &amp; MCP Native Studio</h2>
                        <span className="tt-ns-pill is-accent">{state.agentProfiles.length} Profiles</span>
                        <span className="tt-ns-pill">{state.agentSessions.length} Sessions</span>
                        <span className="tt-ns-pill is-success">{activeMcpCount}/{state.mcpServers.length} MCP Active</span>
                        <span className="tt-ns-pill is-info">{state.llmConnections.length} LLM Routes</span>
                    </div>
                    <button type="button" className="tt-ns-btn is-primary is-sm" disabled={refreshing} onClick={handleRefresh}>
                        {refreshing ? 'Refreshing…' : 'Refresh'}
                    </button>
                </div>
            </div>

            <div className="tt-ns-card">
                <div className="tt-ns-card-header">
                    <h2 className="tt-ns-card-title">Agent Sessions</h2>
                    <button type="button" className="tt-ns-btn is-primary is-sm" disabled={creatingSession} onClick={handleCreateSession}>
                        {creatingSession ? 'Creating…' : '+ New Session'}
                    </button>
                </div>
                <div className="tt-ns-field">
                    <label htmlFor="tt-agent-session-prompt" className="tt-ns-field-label">Quick Run Prompt</label>
                    <input
                        id="tt-agent-session-prompt"
                        className="tt-ns-input"
                        placeholder="Prompt used when clicking Run on a session…"
                        value={quickPrompt}
                        onChange={(e) => setQuickPrompt(e.target.value)}
                    />
                </div>
                {state.agentSessions.length > 0 ? (
                    <ul className="tt-ns-list">
                        {state.agentSessions.map((session) => (
                            <li key={session.sessionId} className="tt-ns-audit-entry">
                                <div className="tt-ns-row-between">
                                    <div className="tt-ns-row">
                                        <span className="tt-ns-item-title">{session.title}</span>
                                        <span className={`tt-ns-pill ${statusPillClass(session.status)}`}>{session.status}</span>
                                        <span className="tt-ns-pill">{session.messageCount} msgs</span>
                                    </div>
                                    <button
                                        type="button"
                                        className="tt-ns-btn is-sm is-primary"
                                        disabled={sessionBusyId === session.sessionId}
                                        onClick={() => handleRunSession(session.sessionId)}
                                    >
                                        {sessionBusyId === session.sessionId ? 'Running…' : 'Run'}
                                    </button>
                                </div>
                                <span className="tt-ns-item-sub">{session.sessionId} · Updated {formatTimestamp(session.updatedAtMs)}</span>
                            </li>
                        ))}
                    </ul>
                ) : (
                    <p className="tt-ns-item-sub">No agent sessions created yet. Click &ldquo;+ New Session&rdquo; to start one.</p>
                )}
            </div>

            <div className="tt-ns-card">
                <div className="tt-ns-card-header">
                    <h2 className="tt-ns-card-title">Agent Profiles &amp; Run Timeline</h2>
                    <span className="tt-ns-pill">{state.agentRuns.length} recent runs</span>
                </div>
                <div className="tt-ns-grid-2">
                    <div className="tt-ns-field">
                        <span className="tt-ns-section-label">Profiles</span>
                        {state.agentProfiles.length > 0 ? (
                            <ul className="tt-ns-list">
                                {state.agentProfiles.map((profile) => (
                                    <li key={profile.id} className="tt-ns-audit-entry">
                                        <div className="tt-ns-row-between">
                                            <span className="tt-ns-item-title">{profile.name}</span>
                                            <div className="tt-ns-row">
                                                <span className="tt-ns-pill is-info">{profile.modelTarget}</span>
                                                <span className={`tt-ns-pill ${profile.enabled ? 'is-success' : ''}`.trim()}>
                                                    {profile.enabled ? 'Enabled' : 'Disabled'}
                                                </span>
                                            </div>
                                        </div>
                                        <span className="tt-ns-item-sub">{profile.description || 'No profile description.'}</span>
                                    </li>
                                ))}
                            </ul>
                        ) : <p className="tt-ns-item-sub">No agent profiles configured.</p>}
                    </div>
                    <div className="tt-ns-field">
                        <span className="tt-ns-section-label">Run Timeline</span>
                        {state.agentRuns.length > 0 ? (
                            <ul className="tt-ns-list">
                                {state.agentRuns.map((run) => (
                                    <li key={run.runId} className="tt-ns-audit-entry">
                                        <div className="tt-ns-row-between">
                                            <span className="tt-ns-kv-key">{run.runId}</span>
                                            <span className={`tt-ns-pill ${statusPillClass(run.status)}`}>{run.status}</span>
                                        </div>
                                        <span className="tt-ns-item-sub">{run.summary}</span>
                                        <span className="tt-ns-item-sub">{run.profileId} · {formatTimestamp(run.createdAtMs)}</span>
                                    </li>
                                ))}
                            </ul>
                        ) : <p className="tt-ns-item-sub">No agent runs recorded yet.</p>}
                    </div>
                </div>
            </div>

            <div className="tt-ns-card">
                <div className="tt-ns-card-header">
                    <h2 className="tt-ns-card-title">MCP Servers Registry</h2>
                    <span className="tt-ns-pill">{state.mcpServers.length} registered</span>
                </div>
                {state.mcpServers.length > 0 ? (
                    <ul className="tt-ns-list">
                        {state.mcpServers.map((server) => (
                            <li key={server.id} className="tt-ns-audit-entry">
                                <div className="tt-ns-row-between">
                                    <div className="tt-ns-row">
                                        <span className="tt-ns-item-title">{server.name}</span>
                                        <span className={`tt-ns-pill ${statusPillClass(server.status)}`}>{server.status}</span>
                                        <span className="tt-ns-pill">{server.permissionCount} permission rules</span>
                                        {server.discoveredToolCount !== null ? (
                                            <span className="tt-ns-pill is-info">{server.discoveredToolCount} tools</span>
                                        ) : null}
                                    </div>
                                    <button
                                        type="button"
                                        className={`tt-ns-btn is-sm${server.enabled ? '' : ' is-primary'}`}
                                        disabled={togglingId === server.id}
                                        onClick={() => handleToggleMcp(server.id, !server.enabled)}
                                    >
                                        {server.enabled ? 'Disable' : 'Enable'}
                                    </button>
                                </div>
                                <span className="tt-ns-kv-val">{server.endpoint || 'local stdio / internal'}</span>
                            </li>
                        ))}
                    </ul>
                ) : <p className="tt-ns-item-sub">No MCP servers registered.</p>}
            </div>

            <div className="tt-ns-card">
                <div className="tt-ns-card-header">
                    <h2 className="tt-ns-card-title">LLM Connections</h2>
                    <span className="tt-ns-pill">{state.llmConnections.length} configured</span>
                </div>
                {state.llmConnections.length > 0 ? (
                    <ul className="tt-ns-list">
                        {state.llmConnections.map((conn) => (
                            <li key={conn.id} className="tt-ns-audit-entry">
                                <div className="tt-ns-row-between">
                                    <div className="tt-ns-row">
                                        <span className="tt-ns-item-title">{conn.name}</span>
                                        <span className="tt-ns-pill is-accent">{conn.source}</span>
                                        <span className="tt-ns-pill is-info">{conn.apiFormat ?? 'default'}</span>
                                    </div>
                                    <span className={`tt-ns-pill ${statusPillClass(conn.statusLabel)}`}>{conn.statusLabel}</span>
                                </div>
                                {conn.description ? <span className="tt-ns-item-sub">{conn.description}</span> : null}
                                {conn.endpoint !== null ? <span className="tt-ns-kv-val">{conn.endpoint}</span> : null}
                            </li>
                        ))}
                    </ul>
                ) : <p className="tt-ns-item-sub">No LLM connections configured.</p>}
            </div>
        </section>
    );
}
