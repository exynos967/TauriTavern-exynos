import { useEffect, useMemo, useRef, useState } from 'react';

import { clipText, compactJsonValue, fill, prettyJson, shortIdentifier } from './format';
import type {
    ChatStateClient,
    ChatStateVersion,
    Translate,
    WorldInfoEngineActions,
} from './WorldInfoEngineContract';

export type ChatStateTabProps = {
    state: ChatStateClient;
    actions: WorldInfoEngineActions;
    tr: Translate;
};

type WorkspaceSnapshot = {
    workspaceKey: string;
    versions: ChatStateVersion[];
    globals: Record<string, unknown>;
    error: string;
};

export function ChatStateTab({ state, actions, tr }: ChatStateTabProps) {
    const [snapshot, setSnapshot] = useState<WorkspaceSnapshot | null>(null);
    const [selected, setSelected] = useState<ChatStateVersion | null>(null);
    const [loadingDetail, setLoadingDetail] = useState(false);
    const [detailError, setDetailError] = useState('');
    const [refreshTick, setRefreshTick] = useState(0);
    const loadEpochRef = useRef(0);
    const detailEpochRef = useRef(0);

    useEffect(() => {
        const loadEpoch = ++loadEpochRef.current;
        const detailEpoch = ++detailEpochRef.current;

        void (async () => {
            try {
                const workspaceKey = await state.resolveCurrentWorkspaceKey();
                const [versions, globals] = await Promise.all([
                    state.listStates(workspaceKey),
                    state.getGlobalVariables(),
                ]);
                if (loadEpoch !== loadEpochRef.current) {
                    return;
                }
                const sorted = [...versions].sort((a, b) => b.createdAtMs - a.createdAtMs);
                setSnapshot({
                    workspaceKey,
                    versions: sorted,
                    globals: globals ?? {},
                    error: '',
                });
                setDetailError('');
                setLoadingDetail(false);
                const newest = sorted[0];
                if (newest) {
                    try {
                        const detailed = await state.getState(workspaceKey, newest.stateId);
                        if (loadEpoch === loadEpochRef.current && detailEpoch === detailEpochRef.current) {
                            if (detailed) {
                                setSelected(detailed);
                            } else {
                                setSelected(null);
                                setDetailError(tr('This state snapshot is no longer available.'));
                            }
                        }
                    } catch {
                        if (loadEpoch === loadEpochRef.current && detailEpoch === detailEpochRef.current) {
                            setSelected(newest);
                        }
                    }
                } else if (detailEpoch === detailEpochRef.current) {
                    setSelected(null);
                }
            } catch (reason) {
                if (loadEpoch !== loadEpochRef.current) {
                    return;
                }
                setSnapshot({
                    workspaceKey: '',
                    versions: [],
                    globals: {},
                    error: actions.errorText(reason) || tr('No active chat.'),
                });
                setSelected(null);
                setDetailError('');
                setLoadingDetail(false);
            }
        })();

        return () => {
            loadEpochRef.current += 1;
            detailEpochRef.current += 1;
        };
    }, [actions, refreshTick, state, tr]);

    const selectVersion = async (version: ChatStateVersion) => {
        if (!snapshot?.workspaceKey) {
            return;
        }
        const loadEpoch = loadEpochRef.current;
        const detailEpoch = ++detailEpochRef.current;
        setLoadingDetail(true);
        setDetailError('');
        try {
            const detailed = await state.getState(snapshot.workspaceKey, version.stateId);
            if (loadEpoch === loadEpochRef.current && detailEpoch === detailEpochRef.current) {
                if (detailed) {
                    setSelected(detailed);
                } else {
                    setDetailError(tr('This state snapshot is no longer available.'));
                }
            }
        } catch (reason) {
            if (loadEpoch === loadEpochRef.current && detailEpoch === detailEpochRef.current) {
                setDetailError(actions.errorText(reason) || tr('Failed to load state snapshot.'));
            }
        } finally {
            if (loadEpoch === loadEpochRef.current && detailEpoch === detailEpochRef.current) {
                setLoadingDetail(false);
            }
        }
    };

    const stickyEntries = useMemo(() => (
        Object.entries(selected?.sceneWorkingSet?.timedWorldInfo?.sticky ?? {})
    ), [selected]);

    const cooldownEntries = useMemo(() => (
        Object.entries(selected?.sceneWorkingSet?.timedWorldInfo?.cooldown ?? {})
    ), [selected]);

    const localVarEntries = useMemo(() => (
        Object.entries(selected?.variables ?? {})
    ), [selected]);

    const globalVarEntries = useMemo(() => (
        Object.entries(snapshot?.globals ?? {})
    ), [snapshot]);

    const activeAnchors = selected?.sceneWorkingSet?.activeAnchors ?? [];
    const persistentInjects = selected?.sceneWorkingSet?.persistentInjects ?? [];

    if (!snapshot) {
        return (
            <section className="tt-wie-section" aria-label={tr('Branch State')}>
                <div className="tt-wie-empty-card">
                    <p>{tr('Loading branch state…')}</p>
                </div>
            </section>
        );
    }

    if (!snapshot.workspaceKey) {
        return (
            <section className="tt-wie-section" aria-label={tr('Branch State')}>
                <div className="tt-wie-empty-card">
                    <i className="fa-solid fa-code-branch" aria-hidden="true" />
                    <p>{snapshot.error || tr('No chat is open.')}</p>
                    <button
                        type="button"
                        className="menu_button menu_button_icon tt-wie-btn"
                        onClick={() => setRefreshTick(tick => tick + 1)}
                    >
                        <i className="fa-solid fa-arrows-rotate" aria-hidden="true" />
                        <span>{tr('Refresh')}</span>
                    </button>
                </div>
            </section>
        );
    }

    return (
        <section className="tt-wie-section" aria-label={tr('Branch State')}>
            <div className="tt-wie-card tt-wie-toolbar-card">
                <div className="tt-wie-bar">
                    <div className="tt-wie-card-title-group">
                        <span className="tt-wie-field-label">{tr('Workspace')}</span>
                        <code className="tt-wie-mono-pill" title={snapshot.workspaceKey}>
                            {clipText(snapshot.workspaceKey, 56)}
                        </code>
                    </div>
                    <div className="tt-wie-actions tt-wie-bar-end">
                        <button
                            type="button"
                            className="menu_button menu_button_icon tt-wie-btn"
                            onClick={() => void actions.copyText(snapshot.workspaceKey)}
                        >
                            <i className="fa-solid fa-copy" aria-hidden="true" />
                            <span>{tr('Copy')}</span>
                        </button>
                        <button
                            type="button"
                            className="menu_button menu_button_icon tt-wie-btn"
                            onClick={() => setRefreshTick(tick => tick + 1)}
                        >
                            <i className="fa-solid fa-arrows-rotate" aria-hidden="true" />
                            <span>{tr('Refresh')}</span>
                        </button>
                    </div>
                </div>
            </div>

            {detailError && (
                <output className="tt-wie-banner tt-wie-banner-error" role="alert">
                    {detailError}
                </output>
            )}

            <div className="tt-wie-split">
                <div className="tt-wie-list-pane">
                    {snapshot.versions.length === 0 ? (
                        <p className="tt-wie-muted-text tt-wie-pane-placeholder">
                            {tr('No branch state snapshots recorded yet.')}
                        </p>
                    ) : (
                        <ol className="tt-wie-list" aria-label={tr('Chat state versions')}>
                            {snapshot.versions.map((version) => (
                                <li key={version.stateId} className="tt-wie-timeline-item">
                                    <button
                                        type="button"
                                        className="tt-wie-list-btn"
                                        aria-pressed={selected?.stateId === version.stateId}
                                        onClick={() => void selectVersion(version)}
                                    >
                                        <div className="tt-wie-entry-row-top">
                                            <span className="tt-wie-entry-title">
                                                {new Date(version.createdAtMs).toLocaleString()}
                                            </span>
                                            <span className="tt-wie-entry-uid">
                                                {shortIdentifier(version.stateId, 10)}
                                            </span>
                                        </div>
                                        <div className="tt-wie-pill-row">
                                            <span className="tt-wie-pill">
                                                {version.parentStateId
                                                    ? fill(tr('Parent: {id}'), { id: shortIdentifier(version.parentStateId, 8) })
                                                    : tr('Root')}
                                            </span>
                                            {version.runId && (
                                                <span className="tt-wie-pill tt-wie-pill-accent">
                                                    {fill(tr('Run: {id}'), { id: shortIdentifier(version.runId, 8) })}
                                                </span>
                                            )}
                                            <span className="tt-wie-pill tt-wie-pill-muted">
                                                {shortIdentifier(version.contentDigest, 10)}
                                            </span>
                                        </div>
                                    </button>
                                </li>
                            ))}
                        </ol>
                    )}
                </div>

                <div className="tt-wie-detail-stack">
                    {!selected ? (
                        <div className="tt-wie-card tt-wie-empty-card">
                            <p>{tr('Select a state snapshot to inspect its details.')}</p>
                        </div>
                    ) : (
                        <>
                            {loadingDetail && (
                                <output className="tt-wie-banner tt-wie-banner-status" aria-live="polite">
                                    {tr('Loading snapshot…')}
                                </output>
                            )}

                            <div className="tt-wie-card">
                                <div className="tt-wie-card-header">
                                    <h3 className="tt-wie-card-title">{tr('Timed World Info')}</h3>
                                </div>
                                <div className="tt-wie-timed-grid">
                                    <div className="tt-wie-timed-group">
                                        <span className="tt-wie-field-label">{tr('Sticky')}</span>
                                        {stickyEntries.length === 0 ? (
                                            <span className="tt-wie-muted-text">{tr('None active')}</span>
                                        ) : (
                                            <div className="tt-wie-pill-row">
                                                {stickyEntries.map(([entryKey, turns]) => (
                                                    <span key={entryKey} className="tt-wie-timed-pill">
                                                        <span>{clipText(entryKey, 40)}</span>
                                                        <span className="tt-wie-pill tt-wie-pill-accent">
                                                            {fill(tr('{turns} turns'), { turns })}
                                                        </span>
                                                    </span>
                                                ))}
                                            </div>
                                        )}
                                    </div>
                                    <div className="tt-wie-timed-group">
                                        <span className="tt-wie-field-label">{tr('Cooldown')}</span>
                                        {cooldownEntries.length === 0 ? (
                                            <span className="tt-wie-muted-text">{tr('None active')}</span>
                                        ) : (
                                            <div className="tt-wie-pill-row">
                                                {cooldownEntries.map(([entryKey, turns]) => (
                                                    <span key={entryKey} className="tt-wie-timed-pill">
                                                        <span>{clipText(entryKey, 40)}</span>
                                                        <span className="tt-wie-pill tt-wie-pill-warning">
                                                            {fill(tr('{turns} turns'), { turns })}
                                                        </span>
                                                    </span>
                                                ))}
                                            </div>
                                        )}
                                    </div>
                                </div>
                            </div>

                            <div className="tt-wie-card">
                                <div className="tt-wie-card-header">
                                    <div className="tt-wie-card-title-group">
                                        <h3 className="tt-wie-card-title">{tr('Local Variables')}</h3>
                                        <span className="tt-wie-pill">{localVarEntries.length}</span>
                                    </div>
                                    <button
                                        type="button"
                                        className="menu_button menu_button_icon tt-wie-btn"
                                        onClick={() => void actions.copyText(prettyJson(selected.variables))}
                                    >
                                        <i className="fa-solid fa-copy" aria-hidden="true" />
                                        <span>{tr('Copy')}</span>
                                    </button>
                                </div>
                                {localVarEntries.length === 0 ? (
                                    <p className="tt-wie-muted-text">{tr('No local variables in this snapshot.')}</p>
                                ) : (
                                    <dl className="tt-wie-kv-list">
                                        {localVarEntries.map(([varKey, value]) => (
                                            <div key={varKey} className="tt-wie-kv-row">
                                                <dt className="tt-wie-kv-key">{varKey}</dt>
                                                <dd className="tt-wie-kv-val">{compactJsonValue(value, 140)}</dd>
                                            </div>
                                        ))}
                                    </dl>
                                )}
                            </div>

                            <div className="tt-wie-card">
                                <div className="tt-wie-card-header">
                                    <h3 className="tt-wie-card-title">{tr('Active Anchors & Persistent Injects')}</h3>
                                </div>
                                <div className="tt-wie-timed-group">
                                    <span className="tt-wie-field-label">{tr('Active Anchors')}</span>
                                    {activeAnchors.length === 0 ? (
                                        <span className="tt-wie-muted-text">{tr('No active anchors.')}</span>
                                    ) : (
                                        <div className="tt-wie-pill-row">
                                            {activeAnchors.map(anchor => (
                                                <span key={anchor} className="tt-wie-pill">{clipText(anchor, 48)}</span>
                                            ))}
                                        </div>
                                    )}
                                </div>

                                <div className="tt-wie-timed-group">
                                    <span className="tt-wie-field-label">{tr('Persistent Injects')}</span>
                                    {persistentInjects.length === 0 ? (
                                        <span className="tt-wie-muted-text">{tr('No persistent injects.')}</span>
                                    ) : (
                                        <div className="tt-wie-inject-list">
                                            {persistentInjects.map(inject => (
                                                <div key={inject.id} className="tt-wie-inject-item">
                                                    <div className="tt-wie-pill-row">
                                                        <strong>{inject.id}</strong>
                                                        <span className="tt-wie-pill">{inject.role}</span>
                                                        <span className="tt-wie-pill tt-wie-pill-muted">
                                                            {fill(tr('Priority {priority}'), { priority: inject.priority })}
                                                        </span>
                                                        {inject.staticPrefix && (
                                                            <span className="tt-wie-pill tt-wie-pill-accent">
                                                                {tr('Static prefix')}
                                                            </span>
                                                        )}
                                                    </div>
                                                    <pre className="tt-wie-code tt-wie-code-compact">{inject.content}</pre>
                                                </div>
                                            ))}
                                        </div>
                                    )}
                                </div>
                            </div>
                        </>
                    )}

                    <details className="tt-wie-card tt-wie-disclosure">
                        <summary className="tt-wie-disclosure-summary">
                            <span>{fill(tr('Global Variables ({count})'), { count: globalVarEntries.length })}</span>
                        </summary>
                        <div className="tt-wie-disclosure-body">
                            <div className="tt-wie-actions">
                                <button
                                    type="button"
                                    className="menu_button menu_button_icon tt-wie-btn"
                                    onClick={() => void actions.copyText(prettyJson(snapshot.globals))}
                                >
                                    <i className="fa-solid fa-copy" aria-hidden="true" />
                                    <span>{tr('Copy')}</span>
                                </button>
                            </div>
                            {globalVarEntries.length === 0 ? (
                                <p className="tt-wie-muted-text">{tr('No global variables set.')}</p>
                            ) : (
                                <dl className="tt-wie-kv-list">
                                    {globalVarEntries.map(([varKey, value]) => (
                                        <div key={varKey} className="tt-wie-kv-row">
                                            <dt className="tt-wie-kv-key">{varKey}</dt>
                                            <dd className="tt-wie-kv-val">{compactJsonValue(value, 140)}</dd>
                                        </div>
                                    ))}
                                </dl>
                            )}
                        </div>
                    </details>

                    {selected && (
                        <details className="tt-wie-card tt-wie-disclosure">
                            <summary className="tt-wie-disclosure-summary">
                                <span>{tr('Raw JSON & Persist Manifest')}</span>
                            </summary>
                            <div className="tt-wie-disclosure-body">
                                <div className="tt-wie-actions">
                                    <button
                                        type="button"
                                        className="menu_button menu_button_icon tt-wie-btn"
                                        onClick={() => void actions.copyText(prettyJson(selected))}
                                    >
                                        <i className="fa-solid fa-copy" aria-hidden="true" />
                                        <span>{tr('Copy JSON')}</span>
                                    </button>
                                </div>
                                <pre className="tt-wie-code">{prettyJson(selected)}</pre>
                                <span className="tt-wie-field-label">{tr('Persist Manifest')}</span>
                                <pre className="tt-wie-code">
                                    {selected.persistManifestJson ?? tr('No persisted manifest')}
                                </pre>
                            </div>
                        </details>
                    )}
                </div>
            </div>
        </section>
    );
}
