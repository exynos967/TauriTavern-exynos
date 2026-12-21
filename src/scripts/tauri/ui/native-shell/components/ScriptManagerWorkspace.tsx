import { useState } from 'react';
import type {
    NativeScriptItem, NativeScriptScopeKind, NativeShellState, NativeShellStore,
} from '../types.ts';
import { QuickReplyManagerPanel } from './QuickReplyManagerPanel.tsx';
import { RegexManagerPanel } from './RegexManagerPanel.tsx';

export type ScriptManagerWorkspaceProps = { state: NativeShellState; store: NativeShellStore };

type ScopeFilter = 'all' | NativeScriptScopeKind;
type StudioSection = 'scripts' | 'regex' | 'quick-replies';

const STUDIO_SECTIONS: readonly { id: StudioSection; label: string }[] = [
    { id: 'scripts', label: 'Scripts' },
    { id: 'regex', label: '3-Tier Regex' },
    { id: 'quick-replies', label: 'Quick Replies' },
];

const SCOPE_TABS: readonly { id: ScopeFilter; label: string }[] = [
    { id: 'all', label: 'All' },
    { id: 'global', label: 'Global' },
    { id: 'preset', label: 'Preset' },
    { id: 'character', label: 'Char' },
];

const scriptCompositeKey = (script: NativeScriptItem): string => `${script.scopeKind}::${script.ownerId}::${script.id}`;
const isScriptApproved = (script: NativeScriptItem): boolean => Boolean(script.contentSha256 && script.approvedSha256 === script.contentSha256);

function scriptStatusBadge(script: NativeScriptItem): { label: string; tone: string } {
    if (!script.enabled) return { label: 'Disabled', tone: '' };
    if (!script.effectiveEnabled) return { label: 'Scope Disabled', tone: 'is-warning' };
    if (isScriptApproved(script)) return { label: 'Approved', tone: 'is-success' };
    return { label: 'Awaiting SHA-256', tone: 'is-warning' };
}

function scriptBlockReason(script: NativeScriptItem): string | null {
    if (!script.enabled) return 'Script is disabled. Enable the script before triggering buttons.';
    if (!script.effectiveEnabled) return 'Script is inactive because its parent folder or scope is disabled (effectiveEnabled=false).';
    if (!isScriptApproved(script)) return 'Approve the SHA-256 digest before triggering declarative buttons.';
    if (!script.buttonEnabled) return 'Declarative toolbar buttons are disabled for this script.';
    return null;
}

export function ScriptManagerWorkspace({ state, store }: ScriptManagerWorkspaceProps) {
    const [activeSection, setActiveSection] = useState<StudioSection>('scripts');
    const [scopeFilter, setScopeFilter] = useState<ScopeFilter>('all');
    const [selectedKey, setSelectedKey] = useState<string | null>(null);
    const [busy, setBusy] = useState(false);

    const filteredScripts = scopeFilter === 'all'
        ? state.scripts
        : state.scripts.filter((script) => script.scopeKind === scopeFilter);

    const selectedScript = filteredScripts.find((script) => scriptCompositeKey(script) === selectedKey)
        ?? filteredScripts[0]
        ?? null;

    const runAction = (action: () => Promise<void>) => {
        setBusy(true);
        void action().catch(() => {}).finally(() => setBusy(false));
    };

    const violations = state.scriptRuntimeSnapshot.violations;
    const activeTabId = `tt-th-tab-${activeSection}`;
    const activePanelId = `tt-th-panel-${activeSection}`;

    return (
        <div className="tt-ns-workspace-body">
            <div
                className="tt-ns-tab-strip"
                role="tablist"
                aria-label="TavernHelper Studio Sections"
                style={{ flexShrink: 0 }}
            >
                {STUDIO_SECTIONS.map((section) => (
                    <button
                        key={section.id}
                        id={`tt-th-tab-${section.id}`}
                        type="button"
                        role="tab"
                        aria-selected={activeSection === section.id}
                        aria-controls={`tt-th-panel-${section.id}`}
                        className={`tt-ns-tab-btn${activeSection === section.id ? ' is-active' : ''}`}
                        onClick={() => setActiveSection(section.id)}
                    >
                        {section.label}
                    </button>
                ))}
            </div>

            <div
                id={activePanelId}
                role="tabpanel"
                aria-labelledby={activeTabId}
                className="tt-ns-workspace-body"
            >
                {activeSection === 'regex' ? (
                    <RegexManagerPanel state={state} store={store} />
                ) : activeSection === 'quick-replies' ? (
                    <QuickReplyManagerPanel state={state} store={store} />
                ) : (
        <div className="tt-ns-split-workspace">
            <aside className="tt-ns-split-list" aria-label="TavernHelper Scripts List">
                <div className="tt-ns-sidebar-header">
                    <h2 className="tt-ns-sidebar-title">Scoped Scripts</h2>
                    <span className="tt-ns-pill">{filteredScripts.length}</span>
                </div>

                <div className="tt-ns-tab-strip" role="group" aria-label="Script Scope Filter">
                    {SCOPE_TABS.map((tab) => (
                        <button
                            key={tab.id}
                            type="button"
                            className={`tt-ns-tab-btn${scopeFilter === tab.id ? ' is-active' : ''}`}
                            aria-pressed={scopeFilter === tab.id}
                            onClick={() => setScopeFilter(tab.id)}
                        >
                            {tab.label}
                        </button>
                    ))}
                </div>

                <div className="tt-ns-split-list-body">
                    <ul className="tt-ns-list">
                        {filteredScripts.map((script) => {
                            const key = scriptCompositeKey(script);
                            const active = selectedScript ? scriptCompositeKey(selectedScript) === key : false;
                            const status = scriptStatusBadge(script);
                            return (
                                <li key={key}>
                                    <button type="button" className={`tt-ns-list-item-btn${active ? ' is-active' : ''}`} onClick={() => setSelectedKey(key)}>
                                        <div className="tt-ns-item-meta">
                                            <span className="tt-ns-item-title">{script.name}</span>
                                            <span className="tt-ns-item-sub">{script.scopeKind}{script.ownerId ? ` · ${script.ownerId}` : ''}</span>
                                            <div className="tt-ns-row">
                                                <span className={`tt-ns-pill ${status.tone}`.trim()}>{status.label}</span>
                                            </div>
                                        </div>
                                    </button>
                                </li>
                            );
                        })}
                        {filteredScripts.length === 0 ? <li className="tt-ns-item-sub">No scripts registered for this scope.</li> : null}
                    </ul>
                </div>
            </aside>

            <section className="tt-ns-split-detail" aria-label="Script Trust Details and Source">
                {violations.length > 0 ? (
                    <div className="tt-ns-card">
                        <div className="tt-ns-card-header">
                            <h2 className="tt-ns-card-title">Runtime Sandbox Violations ({violations.length})</h2>
                            <button type="button" className="tt-ns-btn is-sm" onClick={() => store.dismissScriptViolations()}>
                                Dismiss
                            </button>
                        </div>
                        <ul className="tt-ns-list">
                            {violations.map((item, idx) => (
                                <li key={`${item.scriptKey}-${idx}`} className="tt-ns-audit-entry">
                                    <span className="tt-ns-kv-key">{item.scriptName || item.scriptKey}</span>
                                    <span className="tt-ns-item-sub">{item.code}: {item.message}</span>
                                </li>
                            ))}
                        </ul>
                    </div>
                ) : null}

                {selectedScript ? (() => {
                    const approved = isScriptApproved(selectedScript);
                    const status = scriptStatusBadge(selectedScript);
                    const target = { scope: selectedScript.scopeKind, ownerId: selectedScript.ownerId, id: selectedScript.id };
                    const canTriggerButtons = selectedScript.enabled && selectedScript.effectiveEnabled && approved && selectedScript.buttonEnabled;
                    const blockReason = scriptBlockReason(selectedScript);

                    return (
                        <>
                            <div className="tt-ns-card">
                                <div className="tt-ns-card-header">
                                    <div className="tt-ns-row">
                                        <h2 className="tt-ns-card-title">{selectedScript.name}</h2>
                                        <span className={`tt-ns-pill ${status.tone}`.trim()}>{status.label}</span>
                                        <span className="tt-ns-pill">{selectedScript.scopeKind}</span>
                                        {selectedScript.ownerId ? <span className="tt-ns-pill">{selectedScript.ownerId}</span> : null}
                                    </div>
                                    <div className="tt-ns-row">
                                        {approved ? (
                                            <button type="button" className="tt-ns-btn is-danger is-sm" disabled={busy} onClick={() => runAction(() => store.revokeScriptApproval(target))}>
                                                Revoke Approval
                                            </button>
                                        ) : (
                                            <button
                                                type="button"
                                                className="tt-ns-btn is-primary is-sm"
                                                disabled={busy || !selectedScript.contentSha256}
                                                onClick={() => runAction(() => store.approveScript({ ...target, expectedSha256: selectedScript.contentSha256 }))}
                                            >
                                                Approve &amp; Run
                                            </button>
                                        )}
                                        <button type="button" className="tt-ns-btn is-sm" disabled={busy} onClick={() => runAction(() => store.toggleScriptEnabled(target, !selectedScript.enabled))}>
                                            {selectedScript.enabled ? 'Disable' : 'Enable'}
                                        </button>
                                    </div>
                                </div>

                                <p className="tt-ns-item-sub">{selectedScript.info || 'No description provided for this script.'}</p>

                                <div className="tt-ns-list">
                                    <div className="tt-ns-kv-row">
                                        <span className="tt-ns-kv-key">effectiveEnabled</span>
                                        <span className={`tt-ns-pill ${selectedScript.effectiveEnabled ? 'is-success' : 'is-warning'}`}>
                                            {selectedScript.effectiveEnabled ? 'Active' : 'Inactive (Parent/Scope Disabled)'}
                                        </span>
                                    </div>
                                    <div className="tt-ns-kv-row">
                                        <span className="tt-ns-kv-key">contentSha256</span>
                                        <span className="tt-ns-kv-val">{selectedScript.contentSha256 || 'none'}</span>
                                    </div>
                                    <div className="tt-ns-kv-row">
                                        <span className="tt-ns-kv-key">approvedSha256</span>
                                        <span className="tt-ns-kv-val">{selectedScript.approvedSha256 ?? 'Not approved'}</span>
                                    </div>
                                </div>
                            </div>

                            <div className="tt-ns-card">
                                <div className="tt-ns-card-header">
                                    <h2 className="tt-ns-card-title">Declarative Buttons</h2>
                                    <span className="tt-ns-pill">{selectedScript.buttonEnabled ? 'Buttons Active' : 'Buttons Hidden'}</span>
                                </div>
                                {selectedScript.buttons.length > 0 ? (
                                    <div className="tt-ns-row">
                                        {selectedScript.buttons.map((btn) => (
                                            <button
                                                key={btn.name}
                                                type="button"
                                                className="tt-ns-btn is-sm"
                                                disabled={busy || !canTriggerButtons}
                                                onClick={() => runAction(() => store.triggerScriptButton(target, btn.name))}
                                            >
                                                {btn.name}
                                            </button>
                                        ))}
                                    </div>
                                ) : (
                                    <p className="tt-ns-item-sub">This script defines no declarative toolbar buttons.</p>
                                )}
                                {!canTriggerButtons && blockReason ? (
                                    <div className="tt-ns-alert-inline">{blockReason}</div>
                                ) : null}
                            </div>

                            <div className="tt-ns-card">
                                <div className="tt-ns-card-header">
                                    <h2 className="tt-ns-card-title">Source Code (Read-Only)</h2>
                                    <span className="tt-ns-pill">QuickJS / Sandboxed</span>
                                </div>
                                <pre className="tt-ns-code-block">{selectedScript.content || '// Empty script body'}</pre>
                            </div>
                        </>
                    );
                })() : (
                    <div className="tt-ns-card">
                        <p className="tt-ns-item-sub">Select a TavernHelper script from the left panel to audit its SHA-256 digest and controls.</p>
                    </div>
                )}
            </section>
        </div>
                )}
            </div>
        </div>
    );
}
