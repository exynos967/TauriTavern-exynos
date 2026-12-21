import { useCallback, useEffect, useMemo, useRef, useState } from 'react';

import { isCommandCancelled } from '../../../util/command-error-utils.js';
import { errorText } from '../../ui/host';
import { assertMountElement, mountStrictRoot, type MountedAppHandle } from '../../ui/mount';
import { ScriptDetailPane } from './ScriptDetailPane';
import { ScriptEditorForm } from './ScriptEditorForm';
import {
    createNewScriptDraft,
    draftToUpsertRecord,
    getScriptStatus,
    scriptCompositeKey,
    scriptToDraft,
    validateScriptManagerBoundary,
    type ScopedScriptViolation,
    type ScriptDraft,
    type ScriptManagerOptions,
    type ScriptScopeFilter,
    type ScriptScopeTarget,
} from './ScriptManagerContract';
import { ScriptViolationsBanner } from './ScriptViolationsBanner';

const SCOPE_TABS: readonly { id: ScriptScopeFilter; label: string }[] = [
    { id: 'all', label: 'All' },
    { id: 'global', label: 'Global' },
    { id: 'preset', label: 'Preset' },
    { id: 'character', label: 'Character' },
];

type EditorState =
    | { mode: 'idle' }
    | { mode: 'create'; draft: ScriptDraft }
    | { mode: 'edit'; draft: ScriptDraft; existing: TauriTavernScriptRecord };

function mergeScripts(
    primary: readonly TauriTavernScriptRecord[],
    extras: readonly TauriTavernScriptRecord[],
): TauriTavernScriptRecord[] {
    const byKey = new Map<string, TauriTavernScriptRecord>();
    for (const item of [...primary, ...extras]) {
        if (!item || item.isFolder) {
            continue;
        }
        byKey.set(scriptCompositeKey(item), item);
    }
    return Array.from(byKey.values());
}

export function ScriptManagerApp({
    api,
    runtime,
    getContext,
    initialScope = 'all',
    tr,
}: ScriptManagerOptions) {
    const [scopeFilter, setScopeFilter] = useState<ScriptScopeFilter>(initialScope);
    const [scripts, setScripts] = useState<TauriTavernScriptRecord[]>([]);
    const [selectedKey, setSelectedKey] = useState<string | null>(null);
    const [editor, setEditor] = useState<EditorState>({ mode: 'idle' });
    const [loading, setLoading] = useState(true);
    const [busy, setBusy] = useState(false);
    const [errorMessage, setErrorMessage] = useState<string | null>(null);
    const [statusMessage, setStatusMessage] = useState<string | null>(null);
    const [violations, setViolations] = useState<ScopedScriptViolation[]>(
        () => runtime?.getSnapshot().violations ?? [],
    );

    const extraScopesRef = useRef<ScriptScopeTarget[]>([]);
    const loadSeqRef = useRef(0);
    const mountedRef = useRef(true);

    const activeContext = getContext();

    const fetchScripts = useCallback(async () => {
        const seq = ++loadSeqRef.current;
        try {
            const ctx = getContext();
            const active = await api.listActiveScripts(ctx);
            const extraLists = await Promise.all(
                extraScopesRef.current.map((target) => api.listScopeScripts(target.scope, target.ownerId)),
            );
            if (!mountedRef.current || seq !== loadSeqRef.current) {
                return;
            }
            setScripts(mergeScripts(active, extraLists.flat()));
            setErrorMessage(null);
        } catch (err: unknown) {
            if (!mountedRef.current || seq !== loadSeqRef.current) {
                return;
            }
            setErrorMessage(errorText(err, tr('Failed to load TavernHelper scripts.')));
        } finally {
            if (mountedRef.current && seq === loadSeqRef.current) {
                setLoading(false);
            }
        }
    }, [api, getContext, tr]);

    const reloadScripts = useCallback(async () => {
        setLoading(true);
        await fetchScripts();
    }, [fetchScripts]);

    useEffect(() => {
        mountedRef.current = true;
        void fetchScripts();
        return () => {
            mountedRef.current = false;
        };
    }, [fetchScripts]);

    useEffect(() => {
        if (!runtime?.subscribe) {
            return;
        }
        return runtime.subscribe((snapshot) => {
            setViolations(snapshot.violations);
        });
    }, [runtime]);

    useEffect(() => {
        if (!api.onScriptScopeChanged) {
            return;
        }
        return api.onScriptScopeChanged(() => {
            void fetchScripts();
        });
    }, [api, fetchScripts]);

    const scopeCounts = useMemo(() => {
        const counts: Record<ScriptScopeFilter, number> = {
            all: scripts.length,
            global: 0,
            preset: 0,
            character: 0,
        };
        for (const script of scripts) {
            counts[script.scopeKind] += 1;
        }
        return counts;
    }, [scripts]);

    const filteredScripts = useMemo(
        () => (scopeFilter === 'all' ? scripts : scripts.filter((s) => s.scopeKind === scopeFilter)),
        [scopeFilter, scripts],
    );

    const selectedScript = useMemo(
        () => filteredScripts.find((s) => scriptCompositeKey(s) === selectedKey) ?? filteredScripts[0] ?? null,
        [filteredScripts, selectedKey],
    );

    const runMutation = async (task: () => Promise<string | void>) => {
        setBusy(true);
        setErrorMessage(null);
        setStatusMessage(null);
        try {
            const feedback = await task();
            await reloadScripts();
            if (mountedRef.current && feedback) {
                setStatusMessage(feedback);
            }
        } catch (err: unknown) {
            if (mountedRef.current && !isCommandCancelled(err)) {
                setErrorMessage(errorText(err, tr('Script operation failed.')));
            }
        } finally {
            if (mountedRef.current) {
                setBusy(false);
            }
        }
    };

    const handleApprove = (script: TauriTavernScriptRecord) => runMutation(async () => {
        const target = {
            scope: script.scopeKind,
            ownerId: script.ownerId,
            id: script.id,
            expectedSha256: script.contentSha256,
        };
        if (runtime) {
            await runtime.approveScript(target);
        } else {
            await api.approveScript(target);
        }
        return `${tr('Approved')}: ${script.name || script.id}`;
    });

    const handleRevoke = (script: TauriTavernScriptRecord) => runMutation(async () => {
        const target = { scope: script.scopeKind, ownerId: script.ownerId, id: script.id };
        if (runtime) {
            await runtime.revokeScriptApproval(target);
        } else {
            await api.revokeScriptApproval(target);
        }
        return `${tr('Revoked approval')}: ${script.name || script.id}`;
    });

    const handleToggleEnabled = (script: TauriTavernScriptRecord) => runMutation(async () => {
        const nextEnabled = !script.enabled;
        await api.upsertScript({ ...script, enabled: nextEnabled });
        if (runtime?.reconcileScope) {
            await runtime.reconcileScope(script.scopeKind, script.ownerId);
        }
        return `${nextEnabled ? tr('Enabled') : tr('Disabled')}: ${script.name || script.id}`;
    });

    const handleDelete = (script: TauriTavernScriptRecord) => runMutation(async () => {
        await api.deleteScript({ scope: script.scopeKind, ownerId: script.ownerId, id: script.id });
        if (runtime?.reconcileScope) {
            await runtime.reconcileScope(script.scopeKind, script.ownerId);
        }
        setEditor({ mode: 'idle' });
        return `${tr('Deleted')}: ${script.name || script.id}`;
    });

    const handleSaveDraft = (draft: ScriptDraft) => runMutation(async () => {
        const existing = editor.mode === 'edit' ? editor.existing : null;
        const record = draftToUpsertRecord(draft, existing);
        const saved = await api.upsertScript(record);
        if (saved.scopeKind !== 'global' && saved.ownerId) {
            const exists = extraScopesRef.current.some(
                (t) => t.scope === saved.scopeKind && t.ownerId === saved.ownerId,
            );
            if (!exists) {
                extraScopesRef.current = [...extraScopesRef.current, { scope: saved.scopeKind, ownerId: saved.ownerId }];
            }
        }
        if (runtime?.reconcileScope) {
            await runtime.reconcileScope(saved.scopeKind, saved.ownerId);
        }
        setSelectedKey(scriptCompositeKey(saved));
        if (scopeFilter !== 'all' && scopeFilter !== saved.scopeKind) {
            setScopeFilter(saved.scopeKind);
        }
        setEditor({ mode: 'idle' });
        return `${tr('Saved')}: ${saved.name || saved.id}`;
    });

    const handleTriggerButton = (script: TauriTavernScriptRecord, buttonName: string) => {
        if (!runtime) {
            setErrorMessage(tr('Background Scoped Script Runtime is inactive.'));
            return;
        }
        const ok = runtime.triggerButton(
            { scope: script.scopeKind, ownerId: script.ownerId, id: script.id },
            buttonName,
        );
        if (ok === false) {
            setErrorMessage(`${tr('Button could not be dispatched')}: ${buttonName}`);
            return;
        }
        setErrorMessage(null);
        setStatusMessage(`${tr('Triggered button')}: ${buttonName}`);
    };

    const handleClearViolations = () => {
        runtime?.clearViolations();
        setViolations([]);
    };

    const startCreate = () => {
        const initialCreateScope: TauriTavernScriptScopeKind = scopeFilter === 'all' ? 'global' : scopeFilter;
        setEditor({
            mode: 'create',
            draft: createNewScriptDraft(initialCreateScope, getContext()),
        });
        setErrorMessage(null);
        setStatusMessage(null);
    };

    const startEdit = (script: TauriTavernScriptRecord) => {
        setEditor({
            mode: 'edit',
            draft: scriptToDraft(script),
            existing: script,
        });
        setErrorMessage(null);
        setStatusMessage(null);
    };

    return (
        <main className="tt-sm-root" aria-label={tr('Script Manager')}>
            <header className="tt-sm-header">
                <div className="tt-sm-title-group">
                    <h2 className="tt-sm-heading">{tr('TavernHelper Script Manager')}</h2>
                    {!runtime ? (
                        <span className="tt-sm-pill tt-sm-pill-pending">
                            {tr('Runtime Inactive')}
                        </span>
                    ) : null}
                </div>
                <div className="tt-sm-actions">
                    <button
                        type="button"
                        className="menu_button tt-sm-btn tt-sm-btn-primary"
                        disabled={busy}
                        onClick={startCreate}
                    >
                        {tr('New Script')}
                    </button>
                    <button
                        type="button"
                        className="menu_button tt-sm-btn"
                        disabled={busy || loading}
                        onClick={() => { void reloadScripts(); }}
                    >
                        {tr('Refresh')}
                    </button>
                </div>
            </header>

            <div className="tt-sm-context-bar">
                <div className="tt-sm-tabs" role="group" aria-label={tr('Script Scope Filter')}>
                    {SCOPE_TABS.map((tab) => (
                        <button
                            key={tab.id}
                            type="button"
                            className={`tt-sm-tab${scopeFilter === tab.id ? ' is-active' : ''}`}
                            aria-pressed={scopeFilter === tab.id}
                            onClick={() => {
                                setScopeFilter(tab.id);
                                if (editor.mode !== 'idle') {
                                    setEditor({ mode: 'idle' });
                                }
                            }}
                        >
                            <span>{tr(tab.label)}</span>
                            <span className="tt-sm-tab-count">{scopeCounts[tab.id]}</span>
                        </button>
                    ))}
                </div>
                <div className="tt-sm-active-owners">
                    {activeContext.presetName ? (
                        <span className="tt-sm-pill">
                            {tr('Preset')}: {activeContext.presetName}
                        </span>
                    ) : null}
                    {activeContext.characterId || activeContext.characterName ? (
                        <span className="tt-sm-pill">
                            {tr('Character')}: {activeContext.characterName || activeContext.characterId}
                        </span>
                    ) : null}
                </div>
            </div>

            {errorMessage ? (
                <div className="tt-sm-notice tt-sm-notice-danger" role="alert">
                    {errorMessage}
                </div>
            ) : null}

            {statusMessage ? (
                <div className="tt-sm-notice tt-sm-notice-info" role="status">
                    {statusMessage}
                </div>
            ) : null}

            <div className="tt-sm-layout">
                <aside className="tt-sm-sidebar" aria-label={tr('Scoped Scripts List')}>
                    {loading && scripts.length === 0 ? (
                        <p className="tt-sm-empty">{tr('Loading scripts...')}</p>
                    ) : filteredScripts.length === 0 ? (
                        <p className="tt-sm-empty">{tr('No scripts registered for this scope.')}</p>
                    ) : (
                        <ul className="tt-sm-list">
                            {filteredScripts.map((script) => {
                                const key = scriptCompositeKey(script);
                                const active = editor.mode === 'idle' && selectedScript !== null
                                    && scriptCompositeKey(selectedScript) === key;
                                const status = getScriptStatus(script, tr);
                                return (
                                    <li key={key}>
                                        <button
                                            type="button"
                                            className={`tt-sm-list-item${active ? ' is-active' : ''}`}
                                            aria-current={active ? 'true' : undefined}
                                            onClick={() => {
                                                setSelectedKey(key);
                                                setEditor({ mode: 'idle' });
                                            }}
                                        >
                                            <span className="tt-sm-list-title">{script.name || script.id}</span>
                                            <span className="tt-sm-list-sub">
                                                {script.scopeKind}
                                                {script.ownerId ? ` · ${script.ownerId}` : ''}
                                            </span>
                                            <span className={`tt-sm-pill tt-sm-pill-${status.kind}`}>
                                                {status.label}
                                            </span>
                                        </button>
                                    </li>
                                );
                            })}
                        </ul>
                    )}
                </aside>

                <section className="tt-sm-main" aria-label={tr('Script Details and Diagnostics')}>
                    <ScriptViolationsBanner
                        violations={violations}
                        onClear={handleClearViolations}
                        tr={tr}
                    />

                    {editor.mode !== 'idle' ? (
                        <ScriptEditorForm
                            key={editor.mode === 'edit' ? scriptCompositeKey(editor.existing) : editor.draft.id}
                            mode={editor.mode}
                            initialDraft={editor.draft}
                            existingScript={editor.mode === 'edit' ? editor.existing : null}
                            context={getContext()}
                            busy={busy}
                            onSave={handleSaveDraft}
                            onCancel={() => setEditor({ mode: 'idle' })}
                            tr={tr}
                        />
                    ) : selectedScript ? (
                        <ScriptDetailPane
                            script={selectedScript}
                            hasRuntime={runtime !== null}
                            busy={busy}
                            onApprove={handleApprove}
                            onRevoke={handleRevoke}
                            onToggleEnabled={handleToggleEnabled}
                            onEdit={startEdit}
                            onDelete={handleDelete}
                            onTriggerButton={handleTriggerButton}
                            tr={tr}
                        />
                    ) : (
                        <div className="tt-sm-card">
                            <p className="tt-sm-muted">
                                {tr('Select a script from the left panel to audit its SHA-256 digest and controls, or create a new script.')}
                            </p>
                        </div>
                    )}
                </section>
            </div>
        </main>
    );
}

export function mountTauriTavernScriptManagerApp(
    mount: unknown,
    options: unknown,
): MountedAppHandle {
    const element = assertMountElement(mount, 'Script Manager mount element is required');
    validateScriptManagerBoundary(options);
    const { unmount } = mountStrictRoot(element, <ScriptManagerApp {...options} />);
    return { unmount };
}
