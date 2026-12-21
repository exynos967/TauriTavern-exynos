import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { stripPng, toErrorMessage } from '../store/storeHelpers.ts';
import type {
    NativeShellState, NativeShellStore, RegexScriptItem, RegexScriptScope, TavernChatContextRef,
} from '../types.ts';

export type RegexManagerPanelProps = { state: NativeShellState; store: NativeShellStore };

const SCOPES: ReadonlyArray<{ id: RegexScriptScope; label: string }> = [
    { id: 'global', label: 'Global' }, { id: 'preset', label: 'Preset' }, { id: 'character', label: 'Character' },
];

const PLACEMENTS: ReadonlyArray<{ code: number; label: string }> = [
    { code: 1, label: '1: User Input' }, { code: 2, label: '2: AI Output' },
    { code: 3, label: '3: Slash Command' }, { code: 5, label: '5: World Info' }, { code: 6, label: '6: Reasoning' },
];

type RuleFlagKey = 'disabled' | 'markdownOnly' | 'promptOnly' | 'runOnEdit';
const RULE_FLAGS: ReadonlyArray<{ id: string; key: RuleFlagKey; label: string }> = [
    { id: 'tt-rx-disabled', key: 'disabled', label: 'Disabled' },
    { id: 'tt-rx-md-only', key: 'markdownOnly', label: 'Markdown Only' },
    { id: 'tt-rx-prompt-only', key: 'promptOnly', label: 'Prompt Only' },
    { id: 'tt-rx-run-edit', key: 'runOnEdit', label: 'Run On Edit' },
];

type PreviewMode = 'display' | 'prompt' | 'permanent';
type LoadStatus = 'idle' | 'loading' | 'ready' | 'error';

type RegexEditorState = {
    scopeKey: string; loadStatus: LoadStatus; loadedScopeKey: string | null;
    rules: RegexScriptItem[]; selectedId: string | null; dirty: boolean; saving: boolean;
    confirmDeleteId: string | null; error: string | null; statusMsg: string | null;
};

const buildScopeKey = (scope: RegexScriptScope, presetName?: string, characterId?: string): string =>
    `${scope}|${presetName ?? ''}|${characterId ?? ''}`;

const pickSelectedId = (prevId: string | null, items: RegexScriptItem[]): string | null =>
    (prevId && items.some((r) => r.id === prevId) ? prevId : (items[0]?.id ?? null));

const createScopeResetState = (scopeKey: string, missingTarget: boolean): RegexEditorState => ({
    scopeKey, loadStatus: missingTarget ? 'idle' : 'loading', loadedScopeKey: null,
    rules: [], selectedId: null, dirty: false, saving: false, confirmDeleteId: null, error: null, statusMsg: null,
});

let nextDraftSeq = 1;

const createDraftRegexRule = (scope: RegexScriptScope): RegexScriptItem => ({
    id: `rx_${scope}_${Date.now()}_${nextDraftSeq++}`, scriptName: 'New Regex Rule',
    findRegex: '', replaceString: '', trimStrings: [], placement: [2],
    disabled: false, markdownOnly: true, promptOnly: false, runOnEdit: false,
    substituteRegex: 0, minDepth: null, maxDepth: null, scope,
});

function parseOptionalInt(raw: string): number | null {
    const trimmed = raw.trim();
    if (!trimmed) return null;
    const parsed = Number.parseInt(trimmed, 10);
    return Number.isSafeInteger(parsed) ? parsed : null;
}

export function RegexManagerPanel({ state, store }: RegexManagerPanelProps) {
    const [scope, setScope] = useState<RegexScriptScope>('global');
    const [reloadNonce, setReloadNonce] = useState(0);

    const [sampleText, setSampleText] = useState('## 钟楼档案\n[OOC: test] 怀表钥匙');
    const [testPlacement, setTestPlacement] = useState<number>(2);
    const [previewMode, setPreviewMode] = useState<PreviewMode>('display');
    const [testing, setTesting] = useState(false);
    const [previewOutput, setPreviewOutput] = useState<string | null>(null);
    const [previewError, setPreviewError] = useState<string | null>(null);

    const selectedChar = state.selectedCharacterAvatar
        ? state.characters.find((c) => c.avatar === state.selectedCharacterAvatar) ?? null
        : null;
    const selectedCharAvatar = selectedChar?.avatar ?? state.selectedCharacterAvatar;
    const selectedCharName = selectedChar?.name ?? null;
    const selectedPresetName = state.selectedPresetName;
    const selectedChatFile = state.selectedChatFile;
    const stableChatId = state.stableChatId;

    const context = useMemo<TavernChatContextRef>(() => {
        const stem = selectedCharAvatar ? stripPng(selectedCharAvatar) : '';
        return {
            ...(stem && selectedChatFile ? { chatRef: { kind: 'character' as const, characterId: stem, fileName: selectedChatFile } } : {}),
            ...(stableChatId ? { stableChatId } : {}),
            ...(stem ? { characterId: stem } : {}),
            ...(selectedCharName ? { characterName: selectedCharName } : {}),
            ...(selectedPresetName ? { presetName: selectedPresetName } : {}),
            userName: '调查员',
        };
    }, [selectedCharAvatar, selectedCharName, selectedChatFile, selectedPresetName, stableChatId]);

    const missingPreset = scope === 'preset' && !selectedPresetName;
    const missingCharacter = scope === 'character' && !selectedCharAvatar;
    const missingTarget = missingPreset || missingCharacter;
    const currentScopeKey = buildScopeKey(scope, context.presetName, context.characterId);

    const [editor, setEditor] = useState<RegexEditorState>(() => createScopeResetState(currentScopeKey, missingTarget));
    const loadSeqRef = useRef(0);
    const activeScopeKeyRef = useRef(currentScopeKey);
    const savingScopeKeyRef = useRef<string | null>(null);
    const saveSeqRef = useRef(0);

    if (editor.scopeKey !== currentScopeKey) {
        setEditor(createScopeResetState(currentScopeKey, missingTarget));
    }

    useLayoutEffect(() => {
        if (activeScopeKeyRef.current !== currentScopeKey) {
            activeScopeKeyRef.current = currentScopeKey;
            loadSeqRef.current += 1;
            saveSeqRef.current += 1;
            savingScopeKeyRef.current = null;
        }
    }, [currentScopeKey]);

    useEffect(() => {
        const targetScopeKey = currentScopeKey;
        activeScopeKeyRef.current = targetScopeKey;
        if (missingTarget) {
            loadSeqRef.current += 1;
            return;
        }
        const loadSeq = ++loadSeqRef.current;
        let cancelled = false;
        void store.client.listRegexScripts(context, scope).then((items) => {
            if (cancelled || loadSeq !== loadSeqRef.current || activeScopeKeyRef.current !== targetScopeKey) return;
            setEditor((prev) => (prev.scopeKey !== targetScopeKey ? prev : {
                ...prev, rules: items, selectedId: pickSelectedId(prev.selectedId, items),
                dirty: false, confirmDeleteId: null, error: null, loadedScopeKey: targetScopeKey, loadStatus: 'ready',
            }));
        }).catch((err: unknown) => {
            if (cancelled || loadSeq !== loadSeqRef.current || activeScopeKeyRef.current !== targetScopeKey) return;
            setEditor((prev) => (prev.scopeKey !== targetScopeKey ? prev : {
                ...prev, rules: [], selectedId: null, dirty: false, confirmDeleteId: null,
                loadedScopeKey: null, error: toErrorMessage(err), loadStatus: 'error',
            }));
        });
        return () => { cancelled = true; loadSeqRef.current += 1; };
    }, [store.client, context, scope, currentScopeKey, missingTarget, reloadNonce]);

    const { loadStatus, loadedScopeKey, rules, selectedId, dirty, saving, confirmDeleteId, error, statusMsg } = editor;
    const isScopeReady = loadStatus === 'ready' && loadedScopeKey === currentScopeKey && !missingTarget;
    const canSave = isScopeReady && !saving && dirty;
    const selectedRule = rules.find((item) => item.id === selectedId) ?? rules[0] ?? null;

    const handleScopeChange = (nextScope: RegexScriptScope) => {
        if (nextScope === scope) return;
        const nextMissing = (nextScope === 'preset' && !selectedPresetName) || (nextScope === 'character' && !selectedCharAvatar);
        const nextScopeKey = buildScopeKey(nextScope, context.presetName, context.characterId);
        activeScopeKeyRef.current = nextScopeKey;
        loadSeqRef.current += 1;
        saveSeqRef.current += 1;
        savingScopeKeyRef.current = null;
        setScope(nextScope);
        setEditor(createScopeResetState(nextScopeKey, nextMissing));
    };

    const handleRetry = () => {
        if (missingTarget) return;
        loadSeqRef.current += 1;
        setEditor(createScopeResetState(currentScopeKey, false));
        setReloadNonce((n) => n + 1);
    };

    const updateRuleById = (id: string, updater: (item: RegexScriptItem) => RegexScriptItem) => {
        if (!isScopeReady || saving) return;
        setEditor((prev) => ({
            ...prev,
            rules: prev.rules.map((item) => (item.id === id ? updater(item) : item)),
            dirty: true,
            statusMsg: null,
        }));
    };

    const handleAddRule = () => {
        if (!isScopeReady || saving) return;
        const draft = createDraftRegexRule(scope);
        setEditor((prev) => ({
            ...prev, rules: [...prev.rules, draft], selectedId: draft.id, dirty: true,
            confirmDeleteId: null, error: null, statusMsg: 'Added draft rule. Click Save Scope to persist.',
        }));
    };

    const handleConfirmDelete = (id: string) => {
        if (!isScopeReady || saving) return;
        setEditor((prev) => {
            const next = prev.rules.filter((item) => item.id !== id);
            return {
                ...prev, rules: next, selectedId: prev.selectedId === id ? (next[0]?.id ?? null) : prev.selectedId,
                confirmDeleteId: null, dirty: true, error: null, statusMsg: 'Removed rule from draft. Click Save Scope to persist.',
            };
        });
    };

    const handleTogglePlacement = (rule: RegexScriptItem, code: number) => {
        const nextPlacement = rule.placement.includes(code)
            ? rule.placement.filter((c) => c !== code)
            : [...rule.placement, code].sort((a, b) => a - b);
        updateRuleById(rule.id, (item) => ({ ...item, placement: nextPlacement }));
    };

    const handleSave = async () => {
        if (!canSave) return;
        const requestScopeKey = currentScopeKey;
        const requestSeq = ++saveSeqRef.current;
        savingScopeKeyRef.current = requestScopeKey;
        setEditor((prev) => (prev.scopeKey !== requestScopeKey ? prev : { ...prev, saving: true, error: null, statusMsg: null }));
        try {
            const saved = await store.client.replaceRegexScripts(context, scope, rules);
            if (activeScopeKeyRef.current !== requestScopeKey || saveSeqRef.current !== requestSeq) return;
            setEditor((prev) => (prev.scopeKey !== requestScopeKey ? prev : {
                ...prev, rules: saved, selectedId: pickSelectedId(prev.selectedId, saved),
                dirty: false, confirmDeleteId: null, statusMsg: `Saved ${saved.length} regex rule(s) to ${scope} scope.`,
            }));
        } catch (err) {
            if (activeScopeKeyRef.current !== requestScopeKey || saveSeqRef.current !== requestSeq) return;
            setEditor((prev) => (prev.scopeKey !== requestScopeKey ? prev : { ...prev, error: toErrorMessage(err) }));
        } finally {
            if (saveSeqRef.current === requestSeq) {
                savingScopeKeyRef.current = null;
                setEditor((prev) => (prev.scopeKey !== requestScopeKey ? prev : { ...prev, saving: false }));
            }
        }
    };

    const handleRunPreview = async () => {
        setTesting(true);
        setPreviewError(null);
        try {
            const formatted = await store.client.formatWithRegex(context, {
                text: sampleText,
                placement: testPlacement,
                isMarkdown: previewMode === 'display',
                isPrompt: previewMode === 'prompt',
            });
            setPreviewOutput(formatted);
        } catch (err) {
            setPreviewError(toErrorMessage(err));
        } finally {
            setTesting(false);
        }
    };

    const scopeOwnerLabel = scope === 'global'
        ? 'Global (all chats)'
        : scope === 'preset'
            ? (selectedPresetName ? `Preset · ${selectedPresetName}` : 'No preset selected')
            : (selectedCharName ? `Character · ${selectedCharName}` : 'No character selected');

    return (
        <div className="tt-ns-split-workspace">
            <aside className="tt-ns-split-list" aria-label="3-Tier Regex Rules List">
                <div className="tt-ns-sidebar-header">
                    <div className="tt-ns-row">
                        <h2 className="tt-ns-sidebar-title">3-Tier Regex</h2>
                        <span className="tt-ns-pill">{rules.length}</span>
                    </div>
                    <button type="button" className="tt-ns-btn is-primary is-sm" disabled={!isScopeReady || saving} onClick={handleAddRule}>
                        + New Rule
                    </button>
                </div>

                <div className="tt-ns-tab-strip" role="group" aria-label="Regex Scope Filter">
                    {SCOPES.map((item) => (
                        <button
                            key={item.id}
                            type="button"
                            className={`tt-ns-tab-btn${scope === item.id ? ' is-active' : ''}`}
                            aria-pressed={scope === item.id}
                            onClick={() => handleScopeChange(item.id)}
                        >
                            {item.label}
                        </button>
                    ))}
                </div>

                <div className="tt-ns-split-list-body">
                    <span className={`tt-ns-pill ${missingTarget ? 'is-warning' : 'is-info'}`}>{scopeOwnerLabel}</span>
                    {loadStatus === 'loading' ? <p className="tt-ns-item-sub">Loading regex rules…</p> : null}
                    <ul className="tt-ns-list">
                        {rules.map((rule) => {
                            const active = selectedRule?.id === rule.id;
                            const label = rule.scriptName.trim() || rule.id;
                            return (
                                <li key={rule.id} className="tt-ns-row" style={{ flexWrap: 'nowrap', gap: '4px' }}>
                                    <button
                                        type="button"
                                        className={`tt-ns-list-item-btn${active ? ' is-active' : ''}`}
                                        onClick={() => setEditor((prev) => ({ ...prev, selectedId: rule.id, confirmDeleteId: null }))}
                                    >
                                        <div className="tt-ns-item-meta">
                                            <span className="tt-ns-item-title">{label}</span>
                                            <span className="tt-ns-item-sub">{rule.findRegex || '(no pattern)'}</span>
                                            <div className="tt-ns-row">
                                                <span className={`tt-ns-pill ${rule.disabled ? 'is-warning' : 'is-success'}`}>
                                                    {rule.disabled ? 'Disabled' : 'Enabled'}
                                                </span>
                                                <span className="tt-ns-pill">P:{rule.placement.join(',') || '-'}</span>
                                            </div>
                                        </div>
                                    </button>
                                    <button
                                        type="button"
                                        className="tt-ns-btn is-sm"
                                        aria-label={`${rule.disabled ? 'Enable' : 'Disable'} ${label}`}
                                        aria-pressed={!rule.disabled}
                                        disabled={!isScopeReady || saving}
                                        onClick={() => updateRuleById(rule.id, (item) => ({ ...item, disabled: !item.disabled }))}
                                    >
                                        {rule.disabled ? 'Enable' : 'Disable'}
                                    </button>
                                </li>
                            );
                        })}
                        {loadStatus === 'ready' && rules.length === 0 ? <li className="tt-ns-item-sub">No regex rules in {scope} scope.</li> : null}
                        {loadStatus === 'error' ? <li className="tt-ns-item-sub">Failed to load {scope} regex rules.</li> : null}
                    </ul>
                </div>
            </aside>

            <section className="tt-ns-split-detail" aria-label="Regex Rule Editor and Live Preview">
                {missingPreset ? (
                    <div className="tt-ns-alert-inline" role="status">
                        No preset is currently selected. Select a preset in Presets &amp; EJS Workbench to edit preset-scoped regex rules.
                    </div>
                ) : null}
                {missingCharacter ? (
                    <div className="tt-ns-alert-inline" role="status">
                        No character is currently selected. Select a character in the sidebar to edit character-scoped regex rules.
                    </div>
                ) : null}
                {error ? (
                    <div className="tt-ns-alert-inline is-danger" role="alert">
                        <div className="tt-ns-row-between">
                            <span>{error}</span>
                            {loadStatus === 'error' && !missingTarget ? (
                                <button type="button" className="tt-ns-btn is-sm" onClick={handleRetry}>Retry</button>
                            ) : null}
                        </div>
                    </div>
                ) : null}
                {statusMsg ? <div className="tt-ns-alert-inline" aria-live="polite">{statusMsg}</div> : null}

                <div className="tt-ns-card">
                    <div className="tt-ns-card-header">
                        <div className="tt-ns-row">
                            <h2 className="tt-ns-card-title">Scope: {scope}</h2>
                            <span className="tt-ns-pill">{rules.length} rules</span>
                            {dirty ? <span className="tt-ns-pill is-warning">Unsaved changes</span> : null}
                        </div>
                        <button type="button" className="tt-ns-btn is-primary is-sm" disabled={!canSave} onClick={() => { void handleSave(); }}>
                            {saving ? 'Saving…' : 'Save Scope'}
                        </button>
                    </div>
                </div>

                {selectedRule ? (
                    <div className="tt-ns-card">
                        <div className="tt-ns-card-header">
                            <div className="tt-ns-row">
                                <h2 className="tt-ns-card-title">{selectedRule.scriptName.trim() || 'Untitled Rule'}</h2>
                                <span className={`tt-ns-pill ${selectedRule.disabled ? 'is-warning' : 'is-success'}`}>
                                    {selectedRule.disabled ? 'Disabled' : 'Enabled'}
                                </span>
                            </div>
                            <div className="tt-ns-row">
                                {confirmDeleteId === selectedRule.id ? (
                                    <>
                                        <button type="button" className="tt-ns-btn is-danger is-sm" disabled={saving} onClick={() => handleConfirmDelete(selectedRule.id)}>
                                            Confirm Delete
                                        </button>
                                        <button type="button" className="tt-ns-btn is-sm" disabled={saving} onClick={() => setEditor((prev) => ({ ...prev, confirmDeleteId: null }))}>Cancel</button>
                                    </>
                                ) : (
                                    <button type="button" className="tt-ns-btn is-danger is-sm" disabled={saving} onClick={() => setEditor((prev) => ({ ...prev, confirmDeleteId: selectedRule.id }))}>
                                        Delete Rule
                                    </button>
                                )}
                            </div>
                        </div>

                        <div className="tt-ns-grid-2">
                            <div className="tt-ns-field">
                                <label htmlFor="tt-rx-name" className="tt-ns-field-label">Script Name</label>
                                <input id="tt-rx-name" className="tt-ns-input" value={selectedRule.scriptName} disabled={saving} onChange={(e) => updateRuleById(selectedRule.id, (item) => ({ ...item, scriptName: e.target.value }))} />
                            </div>
                            <div className="tt-ns-field">
                                <label htmlFor="tt-rx-find" className="tt-ns-field-label">Find Regex</label>
                                <input id="tt-rx-find" className="tt-ns-input is-mono" placeholder="/pattern/gi" value={selectedRule.findRegex} disabled={saving} onChange={(e) => updateRuleById(selectedRule.id, (item) => ({ ...item, findRegex: e.target.value }))} />
                            </div>
                        </div>

                        <div className="tt-ns-field">
                            <label htmlFor="tt-rx-replace" className="tt-ns-field-label">Replace String</label>
                            <textarea id="tt-rx-replace" className="tt-ns-textarea is-mono" rows={2} value={selectedRule.replaceString} disabled={saving} onChange={(e) => updateRuleById(selectedRule.id, (item) => ({ ...item, replaceString: e.target.value }))} />
                        </div>

                        <div className="tt-ns-field">
                            <span className="tt-ns-field-label">Placement</span>
                            <div className="tt-ns-row">
                                {PLACEMENTS.map((p) => (
                                    <label key={p.code} htmlFor={`tt-rx-pl-${p.code}`} className="tt-ns-row">
                                        <input id={`tt-rx-pl-${p.code}`} type="checkbox" checked={selectedRule.placement.includes(p.code)} disabled={saving} onChange={() => handleTogglePlacement(selectedRule, p.code)} />
                                        <span className="tt-ns-field-label">{p.label}</span>
                                    </label>
                                ))}
                            </div>
                        </div>

                        <div className="tt-ns-row">
                            {RULE_FLAGS.map((flag) => (
                                <label key={flag.key} htmlFor={flag.id} className="tt-ns-row">
                                    <input id={flag.id} type="checkbox" checked={selectedRule[flag.key]} disabled={saving} onChange={(e) => updateRuleById(selectedRule.id, (item) => ({ ...item, [flag.key]: e.target.checked }))} />
                                    <span className="tt-ns-field-label">{flag.label}</span>
                                </label>
                            ))}
                        </div>

                        <div className="tt-ns-grid-2">
                            <div className="tt-ns-field">
                                <label htmlFor="tt-rx-min-depth" className="tt-ns-field-label">Min Depth (optional)</label>
                                <input id="tt-rx-min-depth" type="number" className="tt-ns-input" placeholder="None" value={selectedRule.minDepth === null ? '' : String(selectedRule.minDepth)} disabled={saving} onChange={(e) => updateRuleById(selectedRule.id, (item) => ({ ...item, minDepth: parseOptionalInt(e.target.value) }))} />
                            </div>
                            <div className="tt-ns-field">
                                <label htmlFor="tt-rx-max-depth" className="tt-ns-field-label">Max Depth (optional)</label>
                                <input id="tt-rx-max-depth" type="number" className="tt-ns-input" placeholder="None" value={selectedRule.maxDepth === null ? '' : String(selectedRule.maxDepth)} disabled={saving} onChange={(e) => updateRuleById(selectedRule.id, (item) => ({ ...item, maxDepth: parseOptionalInt(e.target.value) }))} />
                            </div>
                        </div>
                    </div>
                ) : (
                    <div className="tt-ns-card">
                        <p className="tt-ns-item-sub">Select a regex rule or click &ldquo;+ New Rule&rdquo; to create one in the {scope} scope.</p>
                    </div>
                )}

                <div className="tt-ns-card">
                    <div className="tt-ns-card-header">
                        <h2 className="tt-ns-card-title">Live Regex Preview Tester</h2>
                        <button type="button" className="tt-ns-btn is-primary is-sm" disabled={testing} onClick={() => { void handleRunPreview(); }}>
                            {testing ? 'Testing…' : 'Test Regex'}
                        </button>
                    </div>
                    {dirty ? <p className="tt-ns-item-sub">Tester runs against saved rules across all 3 tiers. Save Scope first to test draft edits.</p> : null}
                    <div className="tt-ns-grid-2">
                        <div className="tt-ns-field">
                            <label htmlFor="tt-rx-test-placement" className="tt-ns-field-label">Test Placement</label>
                            <select id="tt-rx-test-placement" className="tt-ns-select" value={String(testPlacement)} onChange={(e) => setTestPlacement(Number.parseInt(e.target.value, 10) || 2)}>
                                {PLACEMENTS.map((p) => <option key={p.code} value={String(p.code)}>{p.label}</option>)}
                            </select>
                        </div>
                        <div className="tt-ns-field">
                            <label htmlFor="tt-rx-test-mode" className="tt-ns-field-label">Preview Mode</label>
                            <select id="tt-rx-test-mode" className="tt-ns-select" value={previewMode} onChange={(e) => setPreviewMode(e.target.value as PreviewMode)}>
                                <option value="display">Display (Markdown Only)</option>
                                <option value="prompt">Prompt Only</option>
                                <option value="permanent">Permanent (Neither)</option>
                            </select>
                        </div>
                    </div>
                    <div className="tt-ns-field">
                        <label htmlFor="tt-rx-sample-text" className="tt-ns-field-label">Sample Text</label>
                        <textarea id="tt-rx-sample-text" className="tt-ns-textarea is-mono" rows={2} value={sampleText} onChange={(e) => setSampleText(e.target.value)} />
                    </div>
                    {previewError ? <div className="tt-ns-alert-inline is-danger" role="alert">{previewError}</div> : null}
                    {previewOutput !== null ? (
                        <div className="tt-ns-field">
                            <span className="tt-ns-field-label">Transformed Output</span>
                            <pre className="tt-ns-code-block" aria-label="Regex preview output">{previewOutput}</pre>
                        </div>
                    ) : null}
                </div>
            </section>
        </div>
    );
}
