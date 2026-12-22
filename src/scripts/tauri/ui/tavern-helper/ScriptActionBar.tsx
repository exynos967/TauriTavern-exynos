import { useEffect, useRef, useState } from 'react';

import {
    isScriptApproved,
    isScriptEffectivelyEnabled,
    makeScriptKey,
    type ScopedScriptRuntimeSnapshot,
} from '../../../../tauri/main/services/tavern-helper/scoped-script-runtime.js';
import { isCommandCancelled } from '../../../util/command-error-utils.js';
import { errorText } from '../host.ts';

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
    /** Optionally opens the first-party Script Manager panel. */
    onOpenScriptManager?: () => void | Promise<void>;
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
    onOpenScriptManager,
    className = '',
}: ScriptActionBarProps) {
    const [actionError, setActionError] = useState<string | null>(null);
    const mountedRef = useRef(true);

    useEffect(() => {
        mountedRef.current = true;
        return () => {
            mountedRef.current = false;
        };
    }, []);

    const handleApprove = async (script: TauriTavernScriptRecord) => {
        setActionError(null);
        try {
            await onApproveScript({
                scope: script.scopeKind,
                ownerId: script.ownerId,
                id: script.id,
                expectedSha256: script.contentSha256,
            });
        } catch (err: unknown) {
            if (!mountedRef.current || isCommandCancelled(err)) {
                return;
            }
            setActionError(errorText(err, 'Failed to approve script.'));
        }
    };

    const approvedRunning = onRevokeScriptApproval
        ? snapshot.activeScripts.filter((s) => isScriptEffectivelyEnabled(s) && isScriptApproved(s))
        : [];
    const hasPending = snapshot.pendingApprovals.length > 0;
    const hasButtons = snapshot.visibleButtons.length > 0;
    const hasViolations = snapshot.violations.length > 0;
    const hasApproved = approvedRunning.length > 0;
    const hasManageEntry = typeof onOpenScriptManager === 'function';

    if (!hasPending && !hasButtons && !hasViolations && !hasApproved && !hasManageEntry && !actionError) {
        return null;
    }

    return (
        <section
            className={`tt-script-action-bar ${className}`.trim()}
            aria-label="TavernHelper scripts and actions"
            data-tt-script-bar="true"
        >
            {hasManageEntry && (
                <div className="tt-script-manager-row flex-container flexGap5">
                    <button
                        type="button"
                        className="tt-script-manager-btn menu_button"
                        title="Open Script Manager"
                        onClick={() => {
                            void onOpenScriptManager();
                        }}
                    >
                        <i className="fa-solid fa-scroll" aria-hidden="true"></i>
                        <span>
                            {snapshot.activeScripts.length > 0
                                ? `Script Manager (${snapshot.activeScripts.length})`
                                : 'Script Manager'}
                        </span>
                    </button>
                </div>
            )}
            {hasPending && (
                <div className="tt-script-approval-banner" role="region" aria-label="Pending script approvals">
                    <div className="tt-script-approval-title">
                        {snapshot.pendingApprovals.length} script(s) awaiting SHA-256 approval (approved scripts run in same-origin trusted mode with full host access):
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
                                            void handleApprove(script);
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

            {actionError && (
                <div className="tt-script-violation-banner tt-script-action-error" role="alert">
                    <div className="tt-script-violation-list">{actionError}</div>
                    <button
                        type="button"
                        className="tt-script-violation-dismiss menu_button"
                        onClick={() => setActionError(null)}
                    >
                        Dismiss
                    </button>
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
