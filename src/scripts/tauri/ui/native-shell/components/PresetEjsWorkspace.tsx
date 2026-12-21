import { useState } from 'react';
import type { NativePresetSummary, NativeShellState, NativeShellStore } from '../types.ts';

export type PresetEjsWorkspaceProps = { state: NativeShellState; store: NativeShellStore };

const DEFAULT_EJS_SOURCE = [
    "<% const mood = await getvar('mood') ?? 'steady'; %>",
    "Scene: <%= getvar('location') || '星渊钟楼' %> · Phase: <%= getvar('phase') || '黄昏' %>",
    "Speaker: {{char}} | Investigator: {{user}} | Mood: <%= mood %>",
    "Affection: <%= getvar('affection') || 74 %>",
].join('\n');

type NumericFieldKey = 'temperature' | 'topP' | 'maxContext' | 'maxTokens';

const FIELD_JSON_KEYS: Record<NumericFieldKey, readonly string[]> = {
    temperature: ['temperature', 'temp'],
    topP: ['top_p', 'topP'],
    maxContext: ['openai_max_context', 'max_context', 'maxContext'],
    maxTokens: ['openai_max_tokens', 'max_tokens', 'maxTokens'],
};

const isRecord = (v: unknown): v is Record<string, unknown> => typeof v === 'object' && v !== null && !Array.isArray(v);

function readNumericFromJson(obj: Record<string, unknown>, field: NumericFieldKey, fallback: number): number {
    for (const key of FIELD_JSON_KEYS[field]) {
        const candidate = obj[key];
        if (typeof candidate === 'number' && Number.isFinite(candidate)) return candidate;
    }
    return fallback;
}

function patchJsonNumber(rawJson: string, field: NumericFieldKey, value: number): string | null {
    try {
        const parsed: unknown = JSON.parse(rawJson);
        if (!isRecord(parsed)) return null;
        const keys = FIELD_JSON_KEYS[field];
        const targetKey = keys.find((k) => Object.prototype.hasOwnProperty.call(parsed, k)) ?? keys[0];
        if (!targetKey) return null;
        return JSON.stringify({ ...parsed, [targetKey]: value }, null, 2);
    } catch {
        return null;
    }
}

function formatUnknownValue(value: unknown): string {
    if (typeof value === 'string') return value;
    if (typeof value === 'number' || typeof value === 'boolean') return String(value);
    if (value === null) return 'null';
    if (value === undefined) return 'undefined';
    try { return JSON.stringify(value); } catch { return '[unserializable]'; }
}

const segmentPillTone = (segment: string): string => (
    segment === 'static_prefix' || segment === 'staticPrefix'
        ? 'is-success'
        : segment === 'ephemeral_tail' || segment === 'ephemeralTail'
            ? 'is-accent'
            : 'is-info'
);

type PresetEditorCardProps = {
    preset: NativePresetSummary;
    onSave: (presetType: string, name: string, rawJson: string) => Promise<void>;
};

function PresetEditorCard({ preset, onSave }: PresetEditorCardProps) {
    const [rawJson, setRawJson] = useState(preset.rawJson);
    const [temperature, setTemperature] = useState(String(preset.temperature));
    const [topP, setTopP] = useState(String(preset.topP));
    const [maxContext, setMaxContext] = useState(String(preset.maxContext));
    const [maxTokens, setMaxTokens] = useState(String(preset.maxTokens));
    const [jsonError, setJsonError] = useState<string | null>(null);
    const [saving, setSaving] = useState(false);

    const handleNumericChange = (field: NumericFieldKey, nextText: string) => {
        if (field === 'temperature') setTemperature(nextText);
        else if (field === 'topP') setTopP(nextText);
        else if (field === 'maxContext') setMaxContext(nextText);
        else setMaxTokens(nextText);

        const parsedNum = Number(nextText);
        if (!Number.isFinite(parsedNum)) return;
        const patched = patchJsonNumber(rawJson, field, parsedNum);
        if (patched !== null) { setRawJson(patched); setJsonError(null); }
    };

    const handleRawJsonChange = (nextRaw: string) => {
        setRawJson(nextRaw);
        try {
            const parsed: unknown = JSON.parse(nextRaw);
            if (!isRecord(parsed)) { setJsonError('Preset JSON root must be an object.'); return; }
            setJsonError(null);
            setTemperature(String(readNumericFromJson(parsed, 'temperature', preset.temperature)));
            setTopP(String(readNumericFromJson(parsed, 'topP', preset.topP)));
            setMaxContext(String(readNumericFromJson(parsed, 'maxContext', preset.maxContext)));
            setMaxTokens(String(readNumericFromJson(parsed, 'maxTokens', preset.maxTokens)));
        } catch (error) {
            setJsonError(error instanceof Error ? error.message : 'Invalid JSON');
        }
    };

    const handleSave = () => {
        if (jsonError) return;
        setSaving(true);
        void onSave(preset.presetType, preset.name, rawJson).catch(() => {}).finally(() => setSaving(false));
    };

    return (
        <div className="tt-ns-card">
            <div className="tt-ns-card-header">
                <div className="tt-ns-row">
                    <h2 className="tt-ns-card-title">{preset.name}</h2>
                    <span className="tt-ns-pill is-accent">{preset.presetType}</span>
                </div>
                <button type="button" className="tt-ns-btn is-primary is-sm" disabled={saving || Boolean(jsonError)} onClick={handleSave}>
                    {saving ? 'Saving…' : 'Save Preset to SQLite v8'}
                </button>
            </div>

            <div className="tt-ns-grid-2">
                <div className="tt-ns-field">
                    <label htmlFor="tt-preset-temp" className="tt-ns-field-label">Temperature</label>
                    <input id="tt-preset-temp" type="number" step="0.05" className="tt-ns-input" value={temperature} onChange={(e) => handleNumericChange('temperature', e.target.value)} />
                </div>
                <div className="tt-ns-field">
                    <label htmlFor="tt-preset-top-p" className="tt-ns-field-label">Top-P</label>
                    <input id="tt-preset-top-p" type="number" step="0.01" className="tt-ns-input" value={topP} onChange={(e) => handleNumericChange('topP', e.target.value)} />
                </div>
                <div className="tt-ns-field">
                    <label htmlFor="tt-preset-max-ctx" className="tt-ns-field-label">Max Context</label>
                    <input id="tt-preset-max-ctx" type="number" step="1024" className="tt-ns-input" value={maxContext} onChange={(e) => handleNumericChange('maxContext', e.target.value)} />
                </div>
                <div className="tt-ns-field">
                    <label htmlFor="tt-preset-max-tok" className="tt-ns-field-label">Max Tokens</label>
                    <input id="tt-preset-max-tok" type="number" step="128" className="tt-ns-input" value={maxTokens} onChange={(e) => handleNumericChange('maxTokens', e.target.value)} />
                </div>
            </div>

            <div className="tt-ns-field">
                <div className="tt-ns-row-between">
                    <label htmlFor="tt-preset-json" className="tt-ns-field-label">Raw SQLite v8 Preset JSON</label>
                    {jsonError ? <span className="tt-ns-pill is-danger">{jsonError}</span> : <span className="tt-ns-pill is-success">Valid JSON</span>}
                </div>
                <textarea id="tt-preset-json" className="tt-ns-textarea is-mono" rows={9} value={rawJson} onChange={(e) => handleRawJsonChange(e.target.value)} />
            </div>
        </div>
    );
}

export function PresetEjsWorkspace({ state, store }: PresetEjsWorkspaceProps) {
    const [typeFilter, setTypeFilter] = useState<string>('all');
    const [ejsSource, setEjsSource] = useState(DEFAULT_EJS_SOURCE);
    const [previewBusy, setPreviewBusy] = useState(false);

    const presetTypes = Array.from(new Set(['all', ...state.presets.map((p) => p.presetType)]));
    const visiblePresets = typeFilter === 'all' ? state.presets : state.presets.filter((p) => p.presetType === typeFilter);
    const activePreset = state.presets.find(
        (p) => p.presetType === state.selectedPresetType && p.name === state.selectedPresetName,
    ) ?? visiblePresets[0] ?? state.presets[0] ?? null;

    const runPreview = (task: () => Promise<unknown>) => {
        setPreviewBusy(true);
        void task().catch(() => {}).finally(() => setPreviewBusy(false));
    };

    return (
        <div className="tt-ns-split-workspace">
            <aside className="tt-ns-split-list" aria-label="SQLite v8 Preset List">
                <div className="tt-ns-sidebar-header">
                    <h2 className="tt-ns-sidebar-title">Presets (SQLite v8)</h2>
                    <span className="tt-ns-pill">{state.presets.length}</span>
                </div>

                <div className="tt-ns-tab-strip" role="group" aria-label="Preset Type Filter">
                    {presetTypes.map((kind) => (
                        <button key={kind} type="button" className={`tt-ns-tab-btn${typeFilter === kind ? ' is-active' : ''}`} aria-pressed={typeFilter === kind} onClick={() => setTypeFilter(kind)}>
                            {kind}
                        </button>
                    ))}
                </div>

                <div className="tt-ns-split-list-body">
                    <ul className="tt-ns-list">
                        {visiblePresets.map((preset) => {
                            const isActive = activePreset?.presetType === preset.presetType && activePreset.name === preset.name;
                            return (
                                <li key={`${preset.presetType}::${preset.name}`}>
                                    <button type="button" className={`tt-ns-list-item-btn${isActive ? ' is-active' : ''}`} onClick={() => store.selectPreset(preset.presetType, preset.name)}>
                                        <div className="tt-ns-item-meta">
                                            <span className="tt-ns-item-title">{preset.name}</span>
                                            <span className="tt-ns-item-sub">{preset.presetType} · T={preset.temperature} · {preset.maxContext} ctx</span>
                                        </div>
                                    </button>
                                </li>
                            );
                        })}
                        {visiblePresets.length === 0 ? <li className="tt-ns-item-sub">No presets in this category.</li> : null}
                    </ul>
                </div>
            </aside>

            <section className="tt-ns-split-detail" aria-label="Preset Editor and Live EJS Workbench">
                {activePreset ? (
                    <PresetEditorCard
                        key={`${activePreset.presetType}::${activePreset.name}::${activePreset.rawJson}`}
                        preset={activePreset}
                        onSave={(presetType, name, rawJson) => store.savePreset(presetType, name, rawJson)}
                    />
                ) : (
                    <div className="tt-ns-card"><p className="tt-ns-item-sub">No presets loaded from SQLite v8 yet.</p></div>
                )}

                <div className="tt-ns-card">
                    <div className="tt-ns-card-header">
                        <h2 className="tt-ns-card-title">Live Async QuickJS EJS Prompt Workbench</h2>
                        <div className="tt-ns-row">
                            <button type="button" className="tt-ns-btn is-primary is-sm" disabled={previewBusy} onClick={() => runPreview(() => store.previewEjsTemplate(ejsSource))}>
                                Preview EJS
                            </button>
                            <button type="button" className="tt-ns-btn is-sm" disabled={previewBusy} onClick={() => runPreview(() => store.compileContextPreview())}>
                                Compile 3-Segment Context
                            </button>
                        </div>
                    </div>

                    <div className="tt-ns-field">
                        <label htmlFor="tt-ejs-source" className="tt-ns-field-label">Async EJS Source</label>
                        <textarea id="tt-ejs-source" className="tt-ns-textarea is-mono" rows={5} value={ejsSource} onChange={(e) => setEjsSource(e.target.value)} />
                    </div>

                    {state.ejsPreview ? (
                        <div className="tt-ns-field">
                            <div className="tt-ns-row-between">
                                <span className="tt-ns-field-label">EJS Dry-Run Output</span>
                                <div className="tt-ns-row">
                                    {state.ejsPreview.durationMs !== undefined ? <span className="tt-ns-pill">{state.ejsPreview.durationMs} ms</span> : null}
                                    {state.ejsPreview.totalTokens !== undefined ? <span className="tt-ns-pill is-info">{state.ejsPreview.totalTokens} tok</span> : null}
                                </div>
                            </div>
                            <pre className="tt-ns-code-block">{state.ejsPreview.renderedText || '(empty output)'}</pre>
                            {state.ejsPreview.diagnostics.length > 0 ? (
                                <div className="tt-ns-row">
                                    {state.ejsPreview.diagnostics.map((diag, idx) => <span key={`${diag}-${idx}`} className="tt-ns-pill is-warning">{diag}</span>)}
                                </div>
                            ) : null}
                            {state.ejsPreview.injects && state.ejsPreview.injects.length > 0 ? (
                                <div className="tt-ns-list">
                                    <span className="tt-ns-field-label">Template Injects ({state.ejsPreview.injects.length})</span>
                                    {state.ejsPreview.injects.map((inj, idx) => (
                                        <div key={`${inj.id}-${idx}`} className="tt-ns-audit-entry">
                                            <div className="tt-ns-row-between">
                                                <span className="tt-ns-kv-key">{inj.id}</span>
                                                <div className="tt-ns-row">
                                                    <span className="tt-ns-pill">{inj.role}</span>
                                                    <span className="tt-ns-pill">priority {inj.priority}</span>
                                                    {inj.staticPrefix ? <span className="tt-ns-pill is-success">static_prefix</span> : null}
                                                    {inj.persistent ? <span className="tt-ns-pill is-accent">persistent</span> : null}
                                                </div>
                                            </div>
                                            <span className="tt-ns-item-sub" style={{ whiteSpace: 'normal' }}>{inj.content}</span>
                                        </div>
                                    ))}
                                </div>
                            ) : null}
                            {state.ejsPreview.mutations.length > 0 ? (
                                <div className="tt-ns-list">
                                    {state.ejsPreview.mutations.map((mut, idx) => (
                                        <div key={`${mut.scope}-${mut.key}-${idx}`} className="tt-ns-kv-row">
                                            <span className="tt-ns-kv-key">{mut.scope}.{mut.key}</span>
                                            <span className="tt-ns-kv-val">{formatUnknownValue(mut.value)}</span>
                                        </div>
                                    ))}
                                </div>
                            ) : null}
                        </div>
                    ) : null}

                    {state.contextPreview ? (
                        <div className="tt-ns-field">
                            <div className="tt-ns-row-between">
                                <span className="tt-ns-field-label">Compiled 3-Segment Context Provenance</span>
                                <span className="tt-ns-pill is-accent">{state.contextPreview.totalTokens ?? 0} total tok</span>
                            </div>
                            {state.contextPreview.compiledPieces && state.contextPreview.compiledPieces.length > 0 ? (
                                <ul className="tt-ns-list">
                                    {state.contextPreview.compiledPieces.map((piece, idx) => (
                                        <li key={`${piece.segment}-${piece.label}-${idx}`} className="tt-ns-audit-entry">
                                            <div className="tt-ns-row-between">
                                                <span className="tt-ns-item-title">{piece.label}</span>
                                                <div className="tt-ns-row">
                                                    {piece.sourceKind ? <span className="tt-ns-pill is-info">{piece.sourceKind}</span> : null}
                                                    <span className={`tt-ns-pill ${segmentPillTone(piece.segment)}`}>{piece.segment}</span>
                                                    <span className="tt-ns-pill">{piece.tokens} tok</span>
                                                </div>
                                            </div>
                                            <span className="tt-ns-item-sub">{piece.preview}</span>
                                        </li>
                                    ))}
                                </ul>
                            ) : null}
                            <pre className="tt-ns-code-block">{state.contextPreview.renderedText || '(no preview text)'}</pre>
                        </div>
                    ) : null}
                </div>
            </section>
        </div>
    );
}
