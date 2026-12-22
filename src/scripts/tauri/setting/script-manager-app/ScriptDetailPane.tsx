import { useState } from 'react';

import {
    getScriptBlockReason,
    getScriptStatus,
    isScriptApproved,
    isScriptScopeActive,
    scriptCompositeKey,
} from './ScriptManagerContract';

export type ScriptDetailPaneProps = {
    script: TauriTavernScriptRecord;
    hasRuntime: boolean;
    busy: boolean;
    onApprove: (script: TauriTavernScriptRecord) => Promise<void>;
    onRevoke: (script: TauriTavernScriptRecord) => Promise<void>;
    onToggleEnabled: (script: TauriTavernScriptRecord) => Promise<void>;
    onEdit: (script: TauriTavernScriptRecord) => void;
    onDelete: (script: TauriTavernScriptRecord) => Promise<void>;
    onTriggerButton: (script: TauriTavernScriptRecord, buttonName: string) => void;
    tr: (key: string) => string;
};

export function ScriptDetailPane({
    script,
    hasRuntime,
    busy,
    onApprove,
    onRevoke,
    onToggleEnabled,
    onEdit,
    onDelete,
    onTriggerButton,
    tr,
}: ScriptDetailPaneProps) {
    const [confirmingDeleteKey, setConfirmingDeleteKey] = useState<string | null>(null);

    const compositeKey = scriptCompositeKey(script);
    const isConfirmingDelete = confirmingDeleteKey === compositeKey;
    const approved = isScriptApproved(script);
    const scopeActive = isScriptScopeActive(script);
    const status = getScriptStatus(script, tr);
    const canTriggerButtons = Boolean(
        hasRuntime && script.enabled && scopeActive && approved && script.buttonEnabled,
    );
    const blockReason = getScriptBlockReason(script, hasRuntime, tr);
    const buttons = script.buttons ?? [];

    return (
        <div className="tt-sm-detail-stack">
            <section className="tt-sm-card" aria-label={tr('Script Summary and Controls')}>
                <div className="tt-sm-card-header">
                    <div className="tt-sm-title-group">
                        <h3 className="tt-sm-card-title">{script.name || script.id}</h3>
                        <span className={`tt-sm-pill tt-sm-pill-${status.kind}`}>{status.label}</span>
                        <span className="tt-sm-pill">{script.scopeKind}</span>
                        {script.ownerId ? <span className="tt-sm-pill">{script.ownerId}</span> : null}
                    </div>
                    <div className="tt-sm-actions">
                        {approved ? (
                            <button
                                type="button"
                                className="menu_button tt-sm-btn tt-sm-btn-danger"
                                disabled={busy}
                                onClick={() => { void onRevoke(script); }}
                            >
                                {tr('Revoke Approval')}
                            </button>
                        ) : (
                            <button
                                type="button"
                                className="menu_button tt-sm-btn tt-sm-btn-primary"
                                disabled={busy || !script.contentSha256}
                                onClick={() => { void onApprove(script); }}
                            >
                                {tr('Approve & Run')}
                            </button>
                        )}
                        <button
                            type="button"
                            className="menu_button tt-sm-btn"
                            disabled={busy}
                            onClick={() => { void onToggleEnabled(script); }}
                        >
                            {script.enabled ? tr('Disable') : tr('Enable')}
                        </button>
                        <button
                            type="button"
                            className="menu_button tt-sm-btn"
                            disabled={busy}
                            onClick={() => onEdit(script)}
                        >
                            {tr('Edit')}
                        </button>
                        {isConfirmingDelete ? (
                            <>
                                <button
                                    type="button"
                                    className="menu_button tt-sm-btn tt-sm-btn-danger"
                                    disabled={busy}
                                    onClick={() => {
                                        setConfirmingDeleteKey(null);
                                        void onDelete(script);
                                    }}
                                >
                                    {tr('Confirm Delete')}
                                </button>
                                <button
                                    type="button"
                                    className="menu_button tt-sm-btn"
                                    disabled={busy}
                                    onClick={() => setConfirmingDeleteKey(null)}
                                >
                                    {tr('Cancel')}
                                </button>
                            </>
                        ) : (
                            <button
                                type="button"
                                className="menu_button tt-sm-btn tt-sm-btn-danger"
                                disabled={busy}
                                onClick={() => setConfirmingDeleteKey(compositeKey)}
                            >
                                {tr('Delete')}
                            </button>
                        )}
                    </div>
                </div>

                <p className="tt-sm-muted">
                    {script.info || tr('No description provided for this script.')}
                </p>

                <dl className="tt-sm-kv-grid">
                    <div className="tt-sm-kv-row">
                        <dt className="tt-sm-kv-key">id</dt>
                        <dd className="tt-sm-kv-val">{script.id}</dd>
                    </div>
                    <div className="tt-sm-kv-row">
                        <dt className="tt-sm-kv-key">effectiveEnabled</dt>
                        <dd className="tt-sm-kv-val">
                            <span className={`tt-sm-pill ${scopeActive ? 'tt-sm-pill-approved' : 'tt-sm-pill-scope-disabled'}`}>
                                {scopeActive ? tr('Active') : tr('Inactive (Parent/Scope Disabled)')}
                            </span>
                        </dd>
                    </div>
                    <div className="tt-sm-kv-row">
                        <dt className="tt-sm-kv-key">contentSha256</dt>
                        <dd className="tt-sm-kv-val">{script.contentSha256 || tr('none')}</dd>
                    </div>
                    <div className="tt-sm-kv-row">
                        <dt className="tt-sm-kv-key">approvedSha256</dt>
                        <dd className="tt-sm-kv-val">{script.approvedSha256 ?? tr('Not approved')}</dd>
                    </div>
                </dl>
            </section>

            <section className="tt-sm-card" aria-label={tr('Declarative Buttons')}>
                <div className="tt-sm-card-header">
                    <h3 className="tt-sm-card-title">{tr('Declarative Buttons')}</h3>
                    <span className="tt-sm-pill">
                        {script.buttonEnabled ? tr('Buttons Active') : tr('Buttons Hidden')}
                    </span>
                </div>
                {buttons.length > 0 ? (
                    <div className="tt-sm-actions">
                        {buttons.map((btn) => (
                            <button
                                key={btn.name}
                                type="button"
                                className="menu_button tt-sm-btn"
                                disabled={busy || !canTriggerButtons || btn.visible === false}
                                onClick={() => onTriggerButton(script, btn.name)}
                            >
                                {btn.name}
                                {btn.visible === false ? ` (${tr('Hidden')})` : ''}
                            </button>
                        ))}
                    </div>
                ) : (
                    <p className="tt-sm-muted">{tr('This script defines no declarative toolbar buttons.')}</p>
                )}
                {!canTriggerButtons && blockReason ? (
                    <div className="tt-sm-notice tt-sm-notice-warning">{blockReason}</div>
                ) : null}
            </section>

            <section className="tt-sm-card" aria-label={tr('Source Code')}>
                <div className="tt-sm-card-header">
                    <h3 className="tt-sm-card-title">{tr('Source Code')}</h3>
                    <span className="tt-sm-pill">{tr('Same-Origin Trusted')}</span>
                </div>
                <pre className="tt-sm-code-block">{script.content || '// Empty script body'}</pre>
            </section>
        </div>
    );
}
