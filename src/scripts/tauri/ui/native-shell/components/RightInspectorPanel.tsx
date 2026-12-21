import { useEffect, useMemo, useState, type FormEvent } from 'react';
import { buildScopeBucketKey } from '../store/shellStore.ts';
import type {
    NativeCompiledPiece, NativeProvenanceSegment, NativeScriptItem, NativeShellCommandBus,
    NativeShellCommandResult, NativeShellState, NativeShellStore, NativeVariableTargetOption, RightInspectorTab,
} from '../types.ts';

export type RightInspectorPanelProps = { state: NativeShellState; store: NativeShellStore; commandBus: NativeShellCommandBus };

const TEMPLATE_ARG_KEY = 'template' as const;
const INSPECTOR_TABS: readonly { id: RightInspectorTab; label: string }[] = [
    { id: 'assistant', label: 'Assistant' }, { id: 'state', label: 'State & Vars' }, { id: 'provenance', label: 'Provenance' },
];
const VARIABLE_SCOPES: readonly TauriTavernHelperVariableScope[] = [
    'global', 'preset', 'character', 'chat', 'message', 'script', 'extension',
];
const SEGMENT_META: readonly { key: NativeProvenanceSegment; label: string; pillClass: string }[] = [
    { key: 'static_prefix', label: 'Static Prefix', pillClass: 'is-success' },
    { key: 'history', label: 'Chat History', pillClass: 'is-info' },
    { key: 'ephemeral_tail', label: 'Ephemeral Tail', pillClass: 'is-warning' },
];

const isPlainObject = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v);
const formatClock = (timestampMs: number): string => new Date(timestampMs).toISOString().slice(11, 19);
const scriptTargetKey = (s: Pick<NativeScriptItem, 'scopeKind' | 'ownerId' | 'id'>): string => `${s.scopeKind}/${s.ownerId}/${s.id}`;

function formatValuePreview(value: unknown): string {
    if (typeof value === 'string') return value;
    if (typeof value === 'number' || typeof value === 'boolean' || value === null || value === undefined) return String(value);
    try { return JSON.stringify(value) ?? '[unserializable]'; } catch { return '[unserializable]'; }
}

function parseVariableInput(raw: string): unknown {
    const t = raw.trim();
    if (!t) return '';
    if (t === 'true' || t === 'false' || t === 'null' || /^-?\d+(?:\.\d+)?$/u.test(t)
        || (t.startsWith('{') && t.endsWith('}')) || (t.startsWith('[') && t.endsWith(']')) || (t.startsWith('"') && t.endsWith('"'))) {
        try { return JSON.parse(t) as unknown; } catch { return raw; }
    }
    return raw;
}

function classifySegment(segment: string): NativeProvenanceSegment {
    const n = segment.toLowerCase();
    if (n === 'static_prefix' || n.includes('static') || n.includes('prefix')) return 'static_prefix';
    if (n === 'ephemeral_tail' || n.includes('ephemeral') || n.includes('tail') || n.includes('world')) return 'ephemeral_tail';
    return 'history';
}

function buildDefaultArgsJson(commandName: string, state: NativeShellState): string {
    const presets: Record<string, Record<string, unknown>> = {
        'shell.getSnapshot': {}, 'shell.navigate': { view: 'worldinfo' },
        'shell.setTheme': { theme: state.theme === 'dark' ? 'light' : 'dark' }, 'shell.setInspectorTab': { tab: 'provenance' },
        'chat.selectCharacter': { avatar: state.selectedCharacterAvatar ?? state.characters[0]?.avatar ?? '' },
        'chat.selectChat': { fileName: state.selectedChatFile ?? state.chats[0]?.fileName ?? '' },
        'chat.sendMessage': { content: 'Inspect the clocktower key.', mode: 'chat' }, 'chat.switchSwipe': { messageId: 0, swipeId: 0 },
        'worldinfo.search': { query: state.worldSearchQuery || '钟楼' },
        'worldinfo.upsertEntry': { bookName: state.selectedWorldBook ?? state.worldBooks[0]?.name ?? 'default', uid: 999, comment: 'New Lore Note', keys: ['clocktower'], content: 'Archival entry details.' },
        'preset.select': { presetType: state.selectedPresetType || 'openai', name: state.selectedPresetName ?? state.presets[0]?.name ?? '' },
        'preset.previewEjs': { [TEMPLATE_ARG_KEY]: 'Location: <%= getvar("location") || "Clocktower" %>' },
        'script.approve': { scope: 'global', ownerId: '', id: 'script-id', expectedSha256: '' },
        'script.triggerButton': { scope: 'global', ownerId: '', id: 'mvu-status-sync', buttonName: '刷新状态栏' },
        'state.setVariable': { scope: 'chat', key: 'mood', value: 'focused' },
    };
    return JSON.stringify(presets[commandName] ?? {}, null, 2);
}

function AssistantCommandTab({ state, store, commandBus }: RightInspectorPanelProps) {
    const definitions = useMemo(() => commandBus.listDefinitions(), [commandBus]);
    const [selectedCmd, setSelectedCmd] = useState<string>(() => definitions[0]?.name ?? 'shell.getSnapshot');
    const [argsJson, setArgsJson] = useState<string>(() => buildDefaultArgsJson(definitions[0]?.name ?? 'shell.getSnapshot', state));
    const [validationError, setValidationError] = useState<string | null>(null);
    const [running, setRunning] = useState(false);
    const [lastResult, setLastResult] = useState<NativeShellCommandResult | null>(null);
    const [sessionPrompt, setSessionPrompt] = useState('');
    const [sessionBusy, setSessionBusy] = useState(false);

    const activeSessionId = state.selectedAgentSessionId ?? state.agentSessions[0]?.sessionId ?? '';
    const activeDef = definitions.find((d) => d.name === selectedCmd) ?? definitions[0];
    const newestAudit = useMemo(() => state.commandAuditLog.slice().reverse(), [state.commandAuditLog]);

    const runCommand = async (cmd: string, args: Record<string, unknown>) => {
        setRunning(true);
        setValidationError(null);
        try { setLastResult(await commandBus.execute(cmd, args)); } finally { setRunning(false); }
    };

    const handleRunSelected = async (event: FormEvent) => {
        event.preventDefault();
        let parsed: unknown;
        try { parsed = argsJson.trim() ? JSON.parse(argsJson) : {}; } catch (err) {
            setValidationError(err instanceof Error ? `Invalid JSON arguments: ${err.message}` : 'Invalid JSON arguments');
            return;
        }
        if (!isPlainObject(parsed)) { setValidationError('Arguments must be a JSON object (e.g. {"view": "chat"}).'); return; }
        await runCommand(selectedCmd, parsed);
    };

    const handleCompileProvenancePreset = async () => {
        setRunning(true);
        setValidationError(null);
        try {
            await store.compileContextPreview();
            setLastResult(await commandBus.execute('shell.setInspectorTab', { tab: 'provenance' }));
        } catch { /* error captured in store */ } finally { setRunning(false); }
    };

    const handleRunSession = (event: FormEvent) => {
        event.preventDefault();
        const trimmed = sessionPrompt.trim();
        if (!activeSessionId || !trimmed || sessionBusy) return;
        setSessionBusy(true);
        void store.startAgentSessionRun(activeSessionId, trimmed).then(() => setSessionPrompt('')).catch(() => {}).finally(() => setSessionBusy(false));
    };

    return (
        <>
            <form className="tt-ns-card" onSubmit={handleRunSession}>
                <div className="tt-ns-card-header">
                    <h3 className="tt-ns-card-title">Agent Sessions</h3>
                    <button type="button" className="tt-ns-btn is-sm is-primary" disabled={sessionBusy} onClick={() => { setSessionBusy(true); void store.createAgentSession().catch(() => {}).finally(() => setSessionBusy(false)); }}>Create Session</button>
                </div>
                <div className="tt-ns-field">
                    <label className="tt-ns-field-label" htmlFor="tt-ns-agent-session-select">Active Session</label>
                    <select id="tt-ns-agent-session-select" className="tt-ns-select" value={activeSessionId} onChange={(e) => store.selectAgentSession(e.target.value || null)}>
                        {state.agentSessions.length === 0 ? <option value="">No active sessions</option> : state.agentSessions.map((s) => (
                            <option key={s.sessionId} value={s.sessionId}>{s.title} ({s.messageCount} msgs · {s.status})</option>
                        ))}
                    </select>
                </div>
                <div className="tt-ns-row">
                    <input className="tt-ns-input" aria-label="Agent session prompt" placeholder="Quick prompt for active session…" value={sessionPrompt} onChange={(e) => setSessionPrompt(e.target.value)} />
                    <button type="submit" className="tt-ns-btn is-sm is-primary" disabled={sessionBusy || !activeSessionId || !sessionPrompt.trim()}>{sessionBusy ? 'Running…' : 'Run Session'}</button>
                </div>
            </form>

            <div className="tt-ns-card">
                <div className="tt-ns-card-header">
                    <h3 className="tt-ns-card-title">Direct Command Bus</h3>
                    <span className="tt-ns-pill is-accent">{definitions.length} cmds</span>
                </div>
                <div className="tt-ns-row" role="group" aria-label="Runtime host status">
                    <span className={`tt-ns-pill ${state.runtimeHostStatus.scopedRuntimeActive ? 'is-success' : ''}`}>Scoped Runtime: {state.runtimeHostStatus.scopedRuntimeActive ? 'Active' : 'Off'}</span>
                    {state.runtimeHostStatus.toolsAvailability === 'registered' && <span className="tt-ns-pill is-success">Assistant Tools: {state.runtimeHostStatus.registeredToolIds.length} registered</span>}
                    {state.runtimeHostStatus.toolsAvailability === 'preview_unavailable' && <span className="tt-ns-pill is-info">Preview mode (no Rust tools bridge)</span>}
                    {state.runtimeHostStatus.toolsAvailability === 'unavailable' && <span className="tt-ns-pill">Assistant Tools: Unavailable</span>}
                </div>
                {state.runtimeHostStatus.toolsAvailability === 'error' && (
                    <div className="tt-ns-alert-inline is-danger" role="alert">Assistant Tools Error: {state.runtimeHostStatus.assistantToolsError ?? 'Registration failed'}</div>
                )}
                <div className="tt-ns-row">
                    <button type="button" className="tt-ns-btn is-sm" disabled={running} onClick={() => { void runCommand('shell.getSnapshot', {}); }}>Get Snapshot</button>
                    <button type="button" className="tt-ns-btn is-sm" disabled={running} onClick={() => { void runCommand('shell.setTheme', { theme: state.theme === 'dark' ? 'light' : 'dark' }); }}>Switch Theme</button>
                    <button type="button" className="tt-ns-btn is-sm" disabled={running} onClick={() => { void runCommand('worldinfo.search', { query: state.worldSearchQuery || '钟楼' }); }}>Search WorldInfo</button>
                    <button type="button" className="tt-ns-btn is-sm" disabled={running} onClick={() => { void handleCompileProvenancePreset(); }}>Compile Provenance</button>
                </div>
            </div>

            <form className="tt-ns-card" onSubmit={(e) => { void handleRunSelected(e); }}>
                <h3 className="tt-ns-card-title">Typed Command Runner</h3>
                <div className="tt-ns-field">
                    <label className="tt-ns-field-label" htmlFor="tt-ns-cmd-select">Command</label>
                    <select id="tt-ns-cmd-select" className="tt-ns-select" value={selectedCmd} onChange={(e) => { setSelectedCmd(e.target.value); setArgsJson(buildDefaultArgsJson(e.target.value, state)); setValidationError(null); }}>
                        {definitions.map((def) => <option key={def.name} value={def.name}>{def.name}</option>)}
                    </select>
                </div>
                {activeDef && (
                    <>
                        <p className="tt-ns-item-sub" style={{ margin: 0, whiteSpace: 'normal' }}>{activeDef.description}</p>
                        <details>
                            <summary className="tt-ns-field-label">Parameters Schema</summary>
                            <pre className="tt-ns-code-block" style={{ marginTop: '6px' }}>{JSON.stringify(activeDef.parametersSchema, null, 2)}</pre>
                        </details>
                    </>
                )}
                <div className="tt-ns-field">
                    <label className="tt-ns-field-label" htmlFor="tt-ns-cmd-args">Arguments (JSON)</label>
                    <textarea id="tt-ns-cmd-args" className="tt-ns-textarea is-mono" value={argsJson} onChange={(e) => { setArgsJson(e.target.value); if (validationError) setValidationError(null); }} />
                </div>
                {validationError && <div className="tt-ns-pill is-danger" role="alert" style={{ whiteSpace: 'normal' }}>{validationError}</div>}
                <div className="tt-ns-row-between">
                    <button type="submit" className="tt-ns-btn is-primary" disabled={running}>{running ? 'Running…' : 'Run Command'}</button>
                    {lastResult && <span className={`tt-ns-pill ${lastResult.ok ? 'is-success' : 'is-danger'}`}>{lastResult.ok ? 'Last OK' : 'Last Failed'}</span>}
                </div>
                {lastResult && <pre className="tt-ns-code-block">{lastResult.summary}{lastResult.data !== undefined ? `\n${JSON.stringify(lastResult.data, null, 2)}` : ''}</pre>}
            </form>

            <div className="tt-ns-card">
                <div className="tt-ns-card-header">
                    <h3 className="tt-ns-card-title">Command Audit Log</h3>
                    <span className="tt-ns-pill">{newestAudit.length}</span>
                </div>
                {newestAudit.length === 0 ? <p className="tt-ns-item-sub" style={{ margin: 0 }}>No commands executed yet.</p> : newestAudit.map((entry) => (
                    <div key={entry.id} className="tt-ns-audit-entry">
                        <div className="tt-ns-row-between">
                            <div className="tt-ns-row">
                                <span className={`tt-ns-pill ${entry.ok ? 'is-success' : 'is-danger'}`}>{entry.ok ? 'OK' : 'FAIL'}</span>
                                <code className="tt-ns-kv-key">{entry.command}</code>
                            </div>
                            <span className="tt-ns-msg-floor-tag">{formatClock(entry.timestampMs)}</span>
                        </div>
                        <span>{entry.summary}</span>
                    </div>
                ))}
            </div>
        </>
    );
}

function StateAndVarsTab({ state, store }: Pick<RightInspectorPanelProps, 'state' | 'store'>) {
    const [activeScope, setActiveScope] = useState<TauriTavernHelperVariableScope>('chat');
    const [selectedScriptKey, setSelectedScriptKey] = useState('');
    const [extensionId, setExtensionId] = useState('');
    const [varKey, setVarKey] = useState('');
    const [varValue, setVarValue] = useState('');
    const [saving, setSaving] = useState(false);

    const latestCommitted = activeScope === 'message' && !state.isGenerating
        ? [...state.messages].reverse().find((m) => m.messageId >= 0 && !m.id.startsWith('pending')) ?? null
        : null;
    const latestMessageId = latestCommitted?.messageId;
    const latestSwipeId = latestCommitted?.swipeId;
    const selectedScript = useMemo(() => state.scripts.find((s) => scriptTargetKey(s) === selectedScriptKey) ?? null, [state.scripts, selectedScriptKey]);
    const trimmedExtId = extensionId.trim();
    const { selectedCharacterAvatar, selectedChatFile, stableChatId, selectedPresetName } = state;

    const targetOption = useMemo<NativeVariableTargetOption | null>(() => {
        if (activeScope === 'script') return selectedScript ? { scope: 'script', scriptTarget: { scope: selectedScript.scopeKind, ownerId: selectedScript.ownerId, id: selectedScript.id } } : null;
        if (activeScope === 'extension') return trimmedExtId ? { scope: 'extension', extensionId: trimmedExtId } : null;
        if (activeScope === 'message') {
            return {
                scope: 'message',
                ...(latestMessageId !== undefined ? { messageId: latestMessageId } : {}),
                ...(latestSwipeId !== undefined ? { swipeId: latestSwipeId } : {}),
            };
        }
        return { scope: activeScope };
    }, [activeScope, selectedScript, trimmedExtId, latestMessageId, latestSwipeId]);

    const bucketKey = useMemo(() => {
        if (!targetOption) return null;
        const charId = selectedCharacterAvatar ? selectedCharacterAvatar.replace(/\.png$/iu, '') : '';
        return buildScopeBucketKey(targetOption, {
            ...(charId && selectedChatFile ? { chatRef: { kind: 'character' as const, characterId: charId, fileName: selectedChatFile } } : {}),
            ...(stableChatId ? { stableChatId } : {}), ...(charId ? { characterId: charId } : {}),
            ...(selectedPresetName ? { presetName: selectedPresetName } : {}),
            ...(latestMessageId !== undefined ? { messageId: latestMessageId } : {}),
        });
    }, [targetOption, selectedCharacterAvatar, selectedChatFile, stableChatId, selectedPresetName, latestMessageId]);

    useEffect(() => {
        if (!targetOption || !bucketKey) return;
        void store.loadScopeVariables(targetOption).catch(() => {});
    }, [store, targetOption, bucketKey]);

    const bucket = bucketKey ? (state.scopedVariables[bucketKey] ?? null) : null;
    const missingTargetPrompt = activeScope === 'script' && !selectedScript
        ? 'Select a target script to inspect script variables.'
        : activeScope === 'extension' && !trimmedExtId
            ? 'Enter an extension ID to inspect extension variables.'
            : null;
    const activeVars: Record<string, unknown> = activeScope === 'global'
        ? state.globalVariables
        : activeScope === 'chat' ? state.chatVariables : (bucket ? bucket.variables : {});
    const entries = Object.entries(activeVars);
    const targetReady = targetOption !== null;

    const handleSave = async (event: FormEvent) => {
        event.preventDefault();
        const trimmedKey = varKey.trim();
        if (!targetOption || !trimmedKey || saving) return;
        setSaving(true);
        try {
            await store.setVariable(activeScope, trimmedKey, parseVariableInput(varValue), targetOption);
            setVarKey('');
            setVarValue('');
        } catch { /* error captured in store */ } finally { setSaving(false); }
    };

    const handleDelete = async (key: string) => {
        if (!targetOption || saving) return;
        setSaving(true);
        try { await store.deleteVariable(activeScope, key, targetOption); } catch { /* error captured in store */ } finally { setSaving(false); }
    };

    return (
        <>
            <div className="tt-ns-card">
                <div className="tt-ns-card-header">
                    <h3 className="tt-ns-card-title">7-Scope Variables</h3>
                    <span className="tt-ns-pill is-accent">{activeScope} · {entries.length}</span>
                </div>
                <div className="tt-ns-row" role="group" aria-label="Variable scopes">
                    {VARIABLE_SCOPES.map((scope) => (
                        <button key={scope} type="button" className={`tt-ns-btn is-sm${activeScope === scope ? ' is-primary' : ''}`} aria-pressed={activeScope === scope} onClick={() => setActiveScope(scope)}>{scope}</button>
                    ))}
                </div>
                {activeScope === 'script' && (
                    <select className="tt-ns-select" aria-label="Target script" value={selectedScriptKey} onChange={(e) => setSelectedScriptKey(e.target.value)}>
                        <option value="">-- Select target script --</option>
                        {state.scripts.map((s) => { const k = scriptTargetKey(s); return <option key={k} value={k}>{k}{s.name ? ` (${s.name})` : ''}</option>; })}
                    </select>
                )}
                {activeScope === 'extension' && (
                    <input className="tt-ns-input" aria-label="Extension ID" placeholder="e.g. native-shell" value={extensionId} onChange={(e) => setExtensionId(e.target.value)} />
                )}
                {bucket && (
                    <div className="tt-ns-row-between">
                        <span className="tt-ns-msg-floor-tag">{bucket.scopeKey}</span>
                        <span className="tt-ns-pill">rev {bucket.revision}</span>
                    </div>
                )}
                {bucket?.error && <div className="tt-ns-alert-inline is-danger" role="alert">{bucket.error}</div>}
                {missingTargetPrompt ? (
                    <p className="tt-ns-item-sub" style={{ margin: 0, whiteSpace: 'normal' }}>{missingTargetPrompt}</p>
                ) : entries.length === 0 ? (
                    <p className="tt-ns-item-sub" style={{ margin: 0 }}>No variables stored in &ldquo;{activeScope}&rdquo; scope.</p>
                ) : entries.map(([key, val]) => (
                    <div key={key} className="tt-ns-kv-row">
                        <span className="tt-ns-kv-key">{key}</span>
                        <div className="tt-ns-row" style={{ justifyContent: 'flex-end' }}>
                            <span className="tt-ns-kv-val">{formatValuePreview(val)}</span>
                            <button type="button" className="tt-ns-btn is-sm" aria-label={`Edit ${key}`} onClick={() => { setVarKey(key); setVarValue(typeof val === 'string' ? val : JSON.stringify(val)); }}>Edit</button>
                            <button type="button" className="tt-ns-btn is-sm is-danger" aria-label={`Delete ${key}`} disabled={saving || !targetReady} onClick={() => { void handleDelete(key); }}>Delete</button>
                        </div>
                    </div>
                ))}
            </div>

            <form className="tt-ns-card" onSubmit={(e) => { void handleSave(e); }}>
                <h3 className="tt-ns-card-title">Add / Update Variable</h3>
                <div className="tt-ns-field">
                    <label className="tt-ns-field-label" htmlFor="tt-ns-var-key">Key ({activeScope})</label>
                    <input id="tt-ns-var-key" className="tt-ns-input" placeholder="e.g. affection" value={varKey} onChange={(e) => setVarKey(e.target.value)} />
                </div>
                <div className="tt-ns-field">
                    <label className="tt-ns-field-label" htmlFor="tt-ns-var-val">Value (JSON or text)</label>
                    <input id="tt-ns-var-val" className="tt-ns-input" placeholder='e.g. 80 or "midnight"' value={varValue} onChange={(e) => setVarValue(e.target.value)} />
                </div>
                <button type="submit" className="tt-ns-btn is-primary" disabled={saving || !targetReady || !varKey.trim()}>{saving ? 'Saving…' : 'Save Variable'}</button>
            </form>

            <div className="tt-ns-card">
                <div className="tt-ns-card-header">
                    <h3 className="tt-ns-card-title">Active Branch States</h3>
                    <span className="tt-ns-pill">{state.branchStates.length}</span>
                </div>
                {state.branchStates.length === 0 ? <p className="tt-ns-item-sub" style={{ margin: 0 }}>No committed branch states yet.</p> : state.branchStates.map((node) => (
                    <div key={node.stateId} className="tt-ns-audit-entry">
                        <div className="tt-ns-row-between">
                            <span className={`tt-ns-pill${node.stateId === state.activeStateId ? ' is-accent' : ''}`}>{node.stateId}</span>
                            <span className="tt-ns-msg-floor-tag">{node.parentStateId ? `← ${node.parentStateId}` : 'root'}</span>
                        </div>
                        <span className="tt-ns-item-sub" style={{ whiteSpace: 'normal' }}>Keys: {Object.keys(node.variables).length > 0 ? Object.keys(node.variables).join(', ') : '(none)'}</span>
                    </div>
                ))}
            </div>
        </>
    );
}

function ProvenanceTab({ state, store }: Pick<RightInspectorPanelProps, 'state' | 'store'>) {
    const [compiling, setCompiling] = useState(false);
    const preview = state.contextPreview ?? state.ejsPreview;
    const pieces: NativeCompiledPiece[] = useMemo(() => preview?.compiledPieces ?? [], [preview]);
    const segmentTotals = useMemo(() => {
        const totals: Record<NativeProvenanceSegment, number> = { static_prefix: 0, history: 0, ephemeral_tail: 0 };
        for (const piece of pieces) totals[classifySegment(piece.segment)] += piece.tokens;
        return totals;
    }, [pieces]);
    const totalTokens = preview?.totalTokens ?? (segmentTotals.static_prefix + segmentTotals.history + segmentTotals.ephemeral_tail);

    return (
        <>
            <div className="tt-ns-card">
                <div className="tt-ns-card-header">
                    <h3 className="tt-ns-card-title">Prompt Provenance</h3>
                    <div className="tt-ns-row">
                        {preview && <span className="tt-ns-pill is-accent">{totalTokens} tokens</span>}
                        {preview?.durationMs !== undefined && <span className="tt-ns-pill">{preview.durationMs} ms</span>}
                    </div>
                </div>
                <button type="button" className="tt-ns-btn is-primary" disabled={compiling} onClick={() => { setCompiling(true); void store.compileContextPreview().catch(() => {}).finally(() => setCompiling(false)); }}>
                    {compiling ? 'Compiling…' : 'Compile Prompt Preview'}
                </button>
            </div>

            {!preview ? (
                <div className="tt-ns-card">
                    <p className="tt-ns-item-sub" style={{ margin: 0, whiteSpace: 'normal' }}>
                        Compile a prompt preview to inspect static_prefix, history, ephemeral_tail segments, injects, and diagnostics.
                    </p>
                </div>
            ) : (
                <>
                    <div className="tt-ns-card">
                        <div className="tt-ns-card-header">
                            <h3 className="tt-ns-card-title">3-Segment Token Breakdown</h3>
                            <span className="tt-ns-pill">{state.contextPreview ? 'Context Compiler' : 'EJS Preview'}</span>
                        </div>
                        {SEGMENT_META.map((seg) => {
                            const tokens = segmentTotals[seg.key];
                            const pct = totalTokens > 0 ? Math.round((tokens / totalTokens) * 100) : 0;
                            return <div key={seg.key} className="tt-ns-kv-row"><span className={`tt-ns-pill ${seg.pillClass}`}>{seg.label}</span><span className="tt-ns-kv-val">{tokens} tok ({pct}%)</span></div>;
                        })}
                    </div>

                    {pieces.length > 0 && (
                        <div className="tt-ns-card">
                            <h3 className="tt-ns-card-title">Prompt Pieces ({pieces.length})</h3>
                            {pieces.map((piece, idx) => (
                                <div key={`${piece.segment}:${piece.label}:${idx}`} className="tt-ns-audit-entry">
                                    <div className="tt-ns-row-between">
                                        <strong>{piece.label}</strong>
                                        <div className="tt-ns-row">
                                            {piece.sourceKind && <span className="tt-ns-pill is-info">{piece.sourceKind}</span>}
                                            <span className="tt-ns-pill">{piece.tokens} tok</span>
                                        </div>
                                    </div>
                                    <div className="tt-ns-row-between">
                                        <span className="tt-ns-msg-floor-tag">{piece.segment}</span>
                                        <span className="tt-ns-item-sub">{piece.preview}</span>
                                    </div>
                                </div>
                            ))}
                        </div>
                    )}

                    {preview.injects && preview.injects.length > 0 && (
                        <div className="tt-ns-card">
                            <h3 className="tt-ns-card-title">Template Injects ({preview.injects.length})</h3>
                            {preview.injects.map((inj, idx) => (
                                <div key={`${inj.id}-${idx}`} className="tt-ns-audit-entry">
                                    <div className="tt-ns-row-between">
                                        <span className="tt-ns-kv-key">{inj.id}</span>
                                        <div className="tt-ns-row">
                                            <span className="tt-ns-pill">{inj.role}</span>
                                            <span className="tt-ns-pill">p={inj.priority}</span>
                                            {inj.staticPrefix && <span className="tt-ns-pill is-success">static_prefix</span>}
                                            {inj.persistent && <span className="tt-ns-pill is-accent">persistent</span>}
                                        </div>
                                    </div>
                                    <span className="tt-ns-item-sub" style={{ whiteSpace: 'normal' }}>{inj.content}</span>
                                </div>
                            ))}
                        </div>
                    )}

                    <div className="tt-ns-card">
                        <h3 className="tt-ns-card-title">Diagnostics &amp; Mutations</h3>
                        {preview.diagnostics.length === 0 && preview.mutations.length === 0 ? (
                            <span className="tt-ns-pill is-success">Clean · 0 diagnostics · 0 mutations</span>
                        ) : (
                            <>
                                {preview.diagnostics.map((diag, idx) => <div key={`diag-${idx}`} className="tt-ns-pill is-warning" style={{ whiteSpace: 'normal' }}>{diag}</div>)}
                                {preview.mutations.map((mut, idx) => (
                                    <div key={`mut-${mut.scope}-${mut.key}-${idx}`} className="tt-ns-kv-row">
                                        <span className="tt-ns-kv-key">{mut.scope}.{mut.key}</span>
                                        <span className="tt-ns-kv-val">{formatValuePreview(mut.value)}</span>
                                    </div>
                                ))}
                            </>
                        )}
                        {preview.renderedText && (
                            <details>
                                <summary className="tt-ns-field-label">Rendered Preview</summary>
                                <pre className="tt-ns-code-block" style={{ marginTop: '6px' }}>{preview.renderedText}</pre>
                            </details>
                        )}
                    </div>
                </>
            )}
        </>
    );
}

export function RightInspectorPanel({ state, store, commandBus }: RightInspectorPanelProps) {
    return (
        <aside className="tt-ns-inspector" aria-label="Contextual inspector">
            <div className="tt-ns-tab-strip" role="tablist" aria-label="Inspector sections">
                {INSPECTOR_TABS.map((tab) => (
                    <button
                        key={tab.id} type="button" role="tab" id={`tt-ns-tab-${tab.id}`}
                        aria-selected={state.rightTab === tab.id} aria-controls={`tt-ns-tabpanel-${tab.id}`}
                        className={`tt-ns-tab-btn${state.rightTab === tab.id ? ' is-active' : ''}`}
                        onClick={() => store.setRightTab(tab.id)}
                    >{tab.label}</button>
                ))}
            </div>
            <div className="tt-ns-inspector-body" role="tabpanel" id={`tt-ns-tabpanel-${state.rightTab}`} aria-labelledby={`tt-ns-tab-${state.rightTab}`}>
                {state.rightTab === 'assistant' && <AssistantCommandTab state={state} store={store} commandBus={commandBus} />}
                {state.rightTab === 'state' && <StateAndVarsTab state={state} store={store} />}
                {state.rightTab === 'provenance' && <ProvenanceTab state={state} store={store} />}
            </div>
        </aside>
    );
}
