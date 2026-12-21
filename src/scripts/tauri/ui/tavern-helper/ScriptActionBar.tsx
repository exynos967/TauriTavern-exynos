import {
    isScriptApproved,
    isScriptEffectivelyEnabled,
    makeScriptKey,
    type ScopedScriptRuntimeSnapshot,
} from '../../../../tauri/main/services/tavern-helper/scoped-script-runtime.js';

export type ScriptActionBarProps = {
    /** Current snapshot from `ScopedScriptRuntime` (pending approvals, visible buttons, violations). */
    snapshot: ScopedScriptRuntimeSnapshot;
    /** Dispatches `eventOnButton` (`script_button:<scriptId>:<name>`) strictly to the target script. */
    onTriggerButton: (target: TauriTavernScriptKey, buttonName: string) => void;
    /** Approves a pending external/modified script strictly by composite key and SHA-256 digest. */
    onApproveScript: (target: TauriTavernScriptKey & { expectedSha256: string }) => void | Promise<void>;
    /** Optionally revokes approval for an active script by composite key. */
    onRevokeScriptApproval?: (target: TauriTavernScriptKey) => void | Promise<void>;
    /** Optionally clears diagnostic violation banners. */
    onDismissViolations?: () => void;
    /** Optional CSS class on the outer container. */
    className?: string;
};

/**
 * First-party React 19 Script Action Bar & SHA-256 Script Approval Gate.
 *
 * Surfaces:
 * 1. Explicit SHA-256 approval prompts for imported or modified external TavernHelper scripts;
 * 2. Declarative action buttons exposed by approved `global` / `preset` / `character` scripts;
 * 3. Optional approval revocation controls for running scripts;
 * 4. Fail-fast violation diagnostics when a sandboxed script attempts host DOM escape.
 */
export function ScriptActionBar({
    snapshot,
    onTriggerButton,
    onApproveScript,
    onRevokeScriptApproval,
    onDismissViolations,
    className = '',
}: ScriptActionBarProps) {
    const approvedRunning = onRevokeScriptApproval
        ? snapshot.activeScripts.filter((s) => isScriptEffectivelyEnabled(s) && isScriptApproved(s))
        : [];
    const hasPending = snapshot.pendingApprovals.length > 0;
    const hasButtons = snapshot.visibleButtons.length > 0;
    const hasViolations = snapshot.violations.length > 0;
    const hasApproved = approvedRunning.length > 0;

    if (!hasPending && !hasButtons && !hasViolations && !hasApproved) {
        return null;
    }

    return (
        <section
            className={`tt-script-action-bar ${className}`.trim()}
            aria-label="TavernHelper scripts and actions"
            data-tt-script-bar="true"
        >
            {hasPending && (
                <div className="tt-script-approval-banner" role="region" aria-label="Pending script approvals">
                    <div className="tt-script-approval-title">
                        {snapshot.pendingApprovals.length} script(s) awaiting SHA-256 approval before running:
                    </div>
                    <ul className="tt-script-approval-list">
                        {snapshot.pendingApprovals.map((script) => {
                            const compositeKey = makeScriptKey(script.scopeKind, script.ownerId, script.id);
                            return (
                                <li key={compositeKey} className="tt-script-approval-item">
                                    <span className="tt-script-approval-meta">
                                        <strong>{script.name || script.id}</strong>
                                        {' '}
                                        ({script.scopeKind})
                                        {' · '}
                                        <code>{script.contentSha256.slice(0, 12)}</code>
                                    </span>
                                    <button
                                        type="button"
                                        className="tt-script-approve-btn menu_button"
                                        onClick={() => {
                                            void onApproveScript({
                                                scope: script.scopeKind,
                                                ownerId: script.ownerId,
                                                id: script.id,
                                                expectedSha256: script.contentSha256,
                                            });
                                        }}
                                    >
                                        Approve &amp; Run
                                    </button>
                                </li>
                            );
                        })}
                    </ul>
                </div>
            )}

            {hasButtons && (
                <div className="tt-script-buttons-row" role="toolbar" aria-label="Script quick actions">
                    {snapshot.visibleButtons.map((btn) => (
                        <button
                            key={`${btn.scriptKey}:${btn.name}`}
                            type="button"
                            className="tt-script-action-btn menu_button"
                            title={`${btn.scriptName} (${btn.scopeKind})`}
                            onClick={() => onTriggerButton(
                                { scope: btn.scopeKind, ownerId: btn.ownerId, id: btn.scriptId },
                                btn.name,
                            )}
                        >
                            {btn.name}
                        </button>
                    ))}
                </div>
            )}

            {hasApproved && onRevokeScriptApproval && (
                <div className="tt-script-approved-row" role="region" aria-label="Running approved scripts">
                    {approvedRunning.map((script) => {
                        const compositeKey = makeScriptKey(script.scopeKind, script.ownerId, script.id);
                        return (
                            <button
                                key={compositeKey}
                                type="button"
                                className="tt-script-revoke-btn menu_button"
                                title={`Revoke approval for ${script.name || script.id} (${script.scopeKind})`}
                                onClick={() => {
                                    void onRevokeScriptApproval({
                                        scope: script.scopeKind,
                                        ownerId: script.ownerId,
                                        id: script.id,
                                    });
                                }}
                            >
                                Revoke: {script.name || script.id}
                            </button>
                        );
                    })}
                </div>
            )}

            {hasViolations && (
                <div className="tt-script-violation-banner" role="alert">
                    <div className="tt-script-violation-list">
                        {snapshot.violations.map((v, idx) => (
                            <div key={`${v.scriptKey}:${v.code}:${idx}`}>
                                <strong>[{v.scriptName}] {v.code}:</strong> {v.message}
                            </div>
                        ))}
                    </div>
                    {onDismissViolations && (
                        <button
                            type="button"
                            className="tt-script-violation-dismiss menu_button"
                            onClick={onDismissViolations}
                        >
                            Dismiss
                        </button>
                    )}
                </div>
            )}
        </section>
    );
}
