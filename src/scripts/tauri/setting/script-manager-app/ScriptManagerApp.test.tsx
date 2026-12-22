/* eslint-disable @typescript-eslint/require-await */
import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, expect, test } from '@rstest/core';

import { ScriptActionBar } from '../../ui/tavern-helper/ScriptActionBar';
import { mountScriptActionBar } from '../../ui/tavern-helper/mountScriptActionBar';
import { ScriptManagerApp, mountTauriTavernScriptManagerApp } from './ScriptManagerApp';
import {
    validateScriptManagerBoundary,
    type ScopedScriptRuntimeSnapshot,
    type ScopedScriptViolation,
    type ScriptManagerApi,
    type ScriptManagerOptions,
    type ScriptManagerRuntime,
} from './ScriptManagerContract';

afterEach(cleanup);

function makeScript(overrides: Partial<TauriTavernScriptRecord> = {}): TauriTavernScriptRecord {
    return {
        id: 'script-1', scopeKind: 'global', ownerId: '', isFolder: false, name: 'Global Helper',
        enabled: true, effectiveEnabled: true, content: 'console.log("hello");',
        contentSha256: 'sha-global-1', approvedSha256: 'sha-global-1', info: 'Runs globally',
        buttonEnabled: true, buttons: [{ name: 'Ping', visible: true }],
        data: { count: 1 }, exportWith: { data: true, button: true }, displayOrder: 0, updatedAtMs: 100,
        ...overrides,
    };
}

function createHarness(initialScripts: TauriTavernScriptRecord[], initialViolations: ScopedScriptViolation[] = []) {
    const store = new Map<string, TauriTavernScriptRecord>(
        initialScripts.map((s) => [`${s.scopeKind}::${s.ownerId}::${s.id}`, { ...s }]),
    );
    let violations = initialViolations.slice();
    const runtimeListeners = new Set<(snap: ScopedScriptRuntimeSnapshot) => void>();
    const scopeListeners = new Set<(evt: { scope: TauriTavernScriptScopeKind; ownerId: string }) => void>();
    const triggeredButtons: Array<{ target: TauriTavernScriptKey | string; buttonName: string }> = [];
    const approvedCalls: Array<TauriTavernScriptKey & { expectedSha256: string }> = [];
    const revokedCalls: TauriTavernScriptKey[] = [];
    const upsertedRecords: TauriTavernScriptRecord[] = [];
    const deletedKeys: TauriTavernScriptKey[] = [];

    const allRecords = () => Array.from(store.values());
    const getSnapshot = (): ScopedScriptRuntimeSnapshot => ({
        activeScripts: allRecords(),
        pendingApprovals: allRecords().filter((s) => s.enabled && s.effectiveEnabled !== false && s.approvedSha256 !== s.contentSha256),
        visibleButtons: [],
        violations: violations.slice(),
    });
    const emitRuntime = () => { const snap = getSnapshot(); for (const fn of runtimeListeners) fn(snap); };
    const emitScope = (scope: TauriTavernScriptScopeKind, ownerId: string) => {
        for (const fn of scopeListeners) fn({ scope, ownerId });
    };

    const api: ScriptManagerApi = {
        listActiveScripts: async () => allRecords().map((s) => ({ ...s })),
        listScopeScripts: async (scope, ownerId = '') => allRecords()
            .filter((s) => s.scopeKind === scope && s.ownerId === ownerId).map((s) => ({ ...s })),
        upsertScript: async (script) => {
            const key = `${script.scopeKind}::${script.ownerId}::${script.id}`;
            const prev = store.get(key);
            const sameContent = Boolean(prev && prev.content === script.content);
            const saved: TauriTavernScriptRecord = {
                ...script,
                effectiveEnabled: script.enabled,
                contentSha256: sameContent ? prev!.contentSha256 : `sha-${script.id}-${script.content.length}`,
                approvedSha256: sameContent ? (prev!.approvedSha256 ?? null) : null,
            };
            store.set(key, saved);
            upsertedRecords.push(saved);
            emitScope(saved.scopeKind, saved.ownerId);
            return { ...saved };
        },
        deleteScript: async (key) => {
            deletedKeys.push(key);
            const deleted = store.delete(`${key.scope}::${key.ownerId}::${key.id}`);
            emitScope(key.scope, key.ownerId);
            return { deleted };
        },
        approveScript: async (key) => {
            approvedCalls.push(key);
            const fullKey = `${key.scope}::${key.ownerId}::${key.id}`;
            const cur = store.get(fullKey);
            if (!cur) throw new Error('Script not found');
            const updated = { ...cur, approvedSha256: key.expectedSha256 };
            store.set(fullKey, updated);
            return { ...updated };
        },
        revokeScriptApproval: async (key) => {
            revokedCalls.push(key);
            const fullKey = `${key.scope}::${key.ownerId}::${key.id}`;
            const cur = store.get(fullKey);
            if (!cur) throw new Error('Script not found');
            const updated = { ...cur, approvedSha256: null };
            store.set(fullKey, updated);
            return { ...updated };
        },
        onScriptScopeChanged: (listener) => {
            scopeListeners.add(listener);
            return () => { scopeListeners.delete(listener); };
        },
    };

    const runtime: ScriptManagerRuntime = {
        getSnapshot,
        subscribe: (listener) => { runtimeListeners.add(listener); return () => { runtimeListeners.delete(listener); }; },
        approveScript: async (target) => { await api.approveScript(target); emitRuntime(); return getSnapshot(); },
        revokeScriptApproval: async (target) => { await api.revokeScriptApproval(target); emitRuntime(); return getSnapshot(); },
        triggerButton: (target, buttonName) => { triggeredButtons.push({ target, buttonName }); return true; },
        clearViolations: () => { violations = []; emitRuntime(); },
        reconcileScope: async () => { emitRuntime(); return getSnapshot(); },
    };

    const options: ScriptManagerOptions = {
        api, runtime,
        getContext: () => ({ presetName: 'DefaultPreset', characterId: 'Alice', characterName: 'Alice' }),
        tr: (key) => key,
    };

    return {
        options, api, runtime, triggeredButtons, approvedCalls, revokedCalls, upsertedRecords, deletedKeys,
        pushViolation(v: ScopedScriptViolation) { violations = [...violations, v]; emitRuntime(); },
    };
}

test('boundary validation requires host API methods, getContext, translator, and mount element', () => {
    const { options } = createHarness([]);
    expect(() => validateScriptManagerBoundary(null)).toThrow('Script Manager options are required');
    expect(() => validateScriptManagerBoundary({ api: {}, runtime: null, getContext: () => ({}), tr: (k: string) => k }))
        .toThrow('tavernHelper is unavailable');
    expect(() => mountTauriTavernScriptManagerApp(null, options)).toThrow('mount element is required');
    expect(() => validateScriptManagerBoundary({ ...options, runtime: null })).not.toThrow();
});

test('filters Global/Preset/Character scopes, displays all 4 statuses, approves/revokes, toggles, and triggers buttons', async () => {
    const harness = createHarness([
        makeScript({ id: 'g1', scopeKind: 'global', ownerId: '', name: 'Global Active', enabled: true, effectiveEnabled: true, contentSha256: 'sha-g1', approvedSha256: 'sha-g1', buttons: [{ name: 'Roll', visible: true }] }),
        makeScript({ id: 'p1', scopeKind: 'preset', ownerId: 'DefaultPreset', name: 'Preset Pending', enabled: true, effectiveEnabled: true, contentSha256: 'sha-p1', approvedSha256: null, buttons: [{ name: 'Buff', visible: true }] }),
        makeScript({ id: 'c1', scopeKind: 'character', ownerId: 'Alice', name: 'Char Scope Off', enabled: true, effectiveEnabled: false, contentSha256: 'sha-c1', approvedSha256: 'sha-c1', buttons: [{ name: 'Heal', visible: true }] }),
        makeScript({ id: 'c2', scopeKind: 'character', ownerId: 'Alice', name: 'Char Disabled', enabled: false, effectiveEnabled: false, contentSha256: 'sha-c2', approvedSha256: null, buttons: [] }),
    ]);

    render(<ScriptManagerApp {...harness.options} />);

    await screen.findByRole('heading', { level: 3, name: 'Global Active' });
    fireEvent.click(screen.getByRole('button', { name: 'Roll' }));
    expect(harness.triggeredButtons).toEqual([
        { target: { scope: 'global', ownerId: '', id: 'g1' }, buttonName: 'Roll' },
    ]);

    fireEvent.click(screen.getByRole('button', { name: 'Revoke Approval' }));
    await waitFor(() => expect(harness.revokedCalls).toHaveLength(1));
    await waitFor(() => { expect(screen.getByRole('button', { name: 'Roll' }).hasAttribute('disabled')).toBe(true); });

    const scopeTabs = screen.getByRole('group', { name: 'Script Scope Filter' });
    fireEvent.click(within(scopeTabs).getByRole('button', { name: /Preset/ }));
    await screen.findByRole('heading', { level: 3, name: 'Preset Pending' });
    expect(screen.getAllByText('Awaiting SHA-256').length).toBeGreaterThan(0);

    fireEvent.click(screen.getByRole('button', { name: 'Approve & Run' }));
    await waitFor(() => {
        expect(harness.approvedCalls).toContainEqual({
            scope: 'preset', ownerId: 'DefaultPreset', id: 'p1', expectedSha256: 'sha-p1',
        });
    });
    await waitFor(() => {
        expect(screen.getByRole('button', { name: 'Disable' }).hasAttribute('disabled')).toBe(false);
    });

    fireEvent.click(screen.getByRole('button', { name: 'Disable' }));
    await waitFor(() => {
        const enableButton = screen.getByRole('button', { name: 'Enable' });
        expect(enableButton.hasAttribute('disabled')).toBe(false);
    });

    fireEvent.click(within(scopeTabs).getByRole('button', { name: /Character/ }));
    await screen.findByRole('heading', { level: 3, name: 'Char Scope Off' });
    expect(screen.getAllByText('Scope Disabled').length).toBeGreaterThan(0);
    expect(screen.getAllByText('Disabled').length).toBeGreaterThan(0);
});

test('creates, edits (preserving metadata), validates empty ownerId, and deletes scripts with confirmation', async () => {
    const harness = createHarness([
        makeScript({ id: 'g-edit', name: 'Original Name', data: { persisted: 42 }, content: 'const a = 1;' }),
    ]);

    render(<ScriptManagerApp {...harness.options} />);
    await screen.findByRole('heading', { level: 3, name: 'Original Name' });

    // Empty name validation
    fireEvent.click(screen.getByRole('button', { name: 'New Script' }));
    fireEvent.click(screen.getByRole('button', { name: 'Save Script' }));
    expect(screen.getByRole('alert').textContent).toContain('Script name is required');

    // Empty/whitespace ownerId validation for Preset and Character scopes
    fireEvent.change(screen.getByLabelText('Script Name'), { target: { value: 'Combat HUD' } });
    fireEvent.change(screen.getByLabelText('Scope'), { target: { value: 'preset' } });
    fireEvent.change(screen.getByLabelText('Preset Owner Name'), { target: { value: '   ' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save Script' }));
    expect(screen.getByRole('alert').textContent).toContain('Preset scope requires a preset name (ownerId).');
    expect(harness.upsertedRecords).toHaveLength(0);

    fireEvent.change(screen.getByLabelText('Scope'), { target: { value: 'character' } });
    fireEvent.change(screen.getByLabelText('Character Owner ID'), { target: { value: '' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save Script' }));
    expect(screen.getByRole('alert').textContent).toContain('Character scope requires a character ID (ownerId).');
    expect(harness.upsertedRecords).toHaveLength(0);

    // Switch back to Global and save a new script with a declarative button.
    fireEvent.change(screen.getByLabelText('Scope'), { target: { value: 'global' } });
    fireEvent.change(screen.getByLabelText('Description'), { target: { value: 'Tracks HP' } });
    fireEvent.change(screen.getByLabelText('New Button Label'), { target: { value: 'Refresh HUD' } });
    fireEvent.click(screen.getByRole('button', { name: 'Add Button' }));
    fireEvent.change(screen.getByLabelText('Source Code'), { target: { value: 'console.log("hud");' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save Script' }));

    await screen.findByRole('heading', { level: 3, name: 'Combat HUD' });
    expect(screen.getByRole('button', { name: 'Refresh HUD' })).toBeTruthy();

    // Edit existing approved script and verify re-approval warning & data preservation.
    const sidebar = screen.getByRole('complementary', { name: 'Scoped Scripts List' });
    fireEvent.click(within(sidebar).getByRole('button', { name: /Original Name/ }));
    await screen.findByRole('heading', { level: 3, name: 'Original Name' });

    fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    fireEvent.change(screen.getByLabelText('Source Code'), { target: { value: 'const a = 2;' } });
    expect(screen.getByText(/requires re-approval/i)).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Save Script' }));

    await waitFor(() => {
        const lastSaved = harness.upsertedRecords[harness.upsertedRecords.length - 1];
        expect(lastSaved?.id).toBe('g-edit');
        expect(lastSaved?.content).toBe('const a = 2;');
        expect(lastSaved?.data).toEqual({ persisted: 42 });
    });

    // Wait for reloadScripts() to settle and busy to clear before triggering Delete.
    await waitFor(() => {
        const deleteButton = screen.getByRole('button', { name: 'Delete' });
        expect(deleteButton.hasAttribute('disabled')).toBe(false);
    });

    // Delete with 2-step confirmation.
    fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    await waitFor(() => {
        const confirmDeleteButton = screen.getByRole('button', { name: 'Confirm Delete' });
        expect(confirmDeleteButton.hasAttribute('disabled')).toBe(false);
    });
    fireEvent.click(screen.getByRole('button', { name: 'Confirm Delete' }));
    await waitFor(() => {
        expect(harness.deletedKeys).toContainEqual({ scope: 'global', ownerId: '', id: 'g-edit' });
    });
});

test('displays and clears runtime sandbox violation diagnostics and works when runtime is inactive', async () => {
    const violation: ScopedScriptViolation = {
        scriptKey: 'global::g1', scopeKind: 'global', ownerId: '', scriptId: 'g1', scriptName: 'Rogue Script',
        code: 'HOST_DOM_ESCAPE', message: 'Attempted to access window.parent.document', operation: 'dom.escape',
    };
    const harness = createHarness([makeScript()], [violation]);

    render(<ScriptManagerApp {...harness.options} />);
    await screen.findByText(/Attempted to access window\.parent\.document/);
    fireEvent.click(screen.getByRole('button', { name: 'Clear Violations' }));
    await waitFor(() => { expect(screen.queryByText(/Attempted to access window\.parent\.document/)).toBeNull(); });

    cleanup();

    // Runtime-inactive mode still allows browsing and disables button execution.
    render(<ScriptManagerApp {...harness.options} runtime={null} />);
    await screen.findByText('Runtime Inactive');
    expect(screen.getByText(/Background Scoped Script Runtime is inactive/i)).toBeTruthy();
    const pingButton = await screen.findByRole('button', { name: 'Ping' });
    expect(pingButton.hasAttribute('disabled')).toBe(true);
});

test('ScriptActionBar and mountScriptActionBar expose Script Manager entry, buttons, Revoke, and Violations Dismiss', () => {
    let opened = 0;
    const triggered: Array<{ target: TauriTavernScriptKey; buttonName: string }> = [];
    const revoked: TauriTavernScriptKey[] = [];
    let dismissedCount = 0;

    const runningScript = makeScript({
        id: 'hud-1', scopeKind: 'character', ownerId: 'Alice', name: 'Combat HUD',
        contentSha256: 'sha-hud-1', approvedSha256: 'sha-hud-1', buttons: [{ name: 'Cast Spell', visible: true }],
    });
    const activeSnapshot: ScopedScriptRuntimeSnapshot = {
        activeScripts: [runningScript],
        pendingApprovals: [],
        visibleButtons: [{
            scriptKey: 'character:Alice:hud-1', scopeKind: 'character', ownerId: 'Alice',
            scriptId: 'hud-1', scriptName: 'Combat HUD', name: 'Cast Spell',
        }],
        violations: [{
            scriptKey: 'character:Alice:hud-1', scopeKind: 'character', ownerId: 'Alice',
            scriptId: 'hud-1', scriptName: 'Combat HUD', code: 'HOST_DOM_ESCAPE',
            message: 'Blocked host DOM escape', operation: 'dom.escape',
        }],
    };

    const { unmount } = render(
        <ScriptActionBar
            snapshot={activeSnapshot}
            onTriggerButton={(target, buttonName) => triggered.push({ target, buttonName })}
            onApproveScript={() => {}}
            onRevokeScriptApproval={(target) => { revoked.push(target); }}
            onDismissViolations={() => { dismissedCount += 1; }}
            onOpenScriptManager={() => { opened += 1; }}
        />,
    );
    fireEvent.click(screen.getByRole('button', { name: 'Script Manager (1)' }));
    expect(opened).toBe(1);
    fireEvent.click(screen.getByRole('button', { name: 'Cast Spell' }));
    expect(triggered).toEqual([{ target: { scope: 'character', ownerId: 'Alice', id: 'hud-1' }, buttonName: 'Cast Spell' }]);
    fireEvent.click(screen.getByRole('button', { name: 'Revoke: Combat HUD' }));
    expect(revoked).toEqual([{ scope: 'character', ownerId: 'Alice', id: 'hud-1' }]);
    const alert = screen.getByRole('alert');
    expect(alert.textContent).toContain('[Combat HUD] HOST_DOM_ESCAPE:');
    expect(alert.textContent).toContain('Blocked host DOM escape');
    fireEvent.click(within(alert).getByRole('button', { name: 'Dismiss' }));
    expect(dismissedCount).toBe(1);
    unmount();

    const emptySnapshot: ScopedScriptRuntimeSnapshot = { activeScripts: [], pendingApprovals: [], visibleButtons: [], violations: [] };
    const mount = document.createElement('div');
    document.body.append(mount);
    const handle = mountScriptActionBar(
        mount,
        {
            getSnapshot: () => emptySnapshot,
            triggerButton: () => true,
            approveScript: async () => emptySnapshot,
            revokeScriptApproval: async () => emptySnapshot,
            clearViolations: () => {},
            subscribe: () => () => {},
        },
        { onOpenScriptManager: () => { opened += 1; } },
    );
    return waitFor(() => {
        fireEvent.click(within(mount).getByRole('button', { name: 'Script Manager' }));
        expect(opened).toBe(2);
    }).finally(() => {
        handle.unmount();
        mount.remove();
    });
});

test('ScriptManagerApp silently finishes when user cancels native script approval dialog and surfaces non-cancel errors', async () => {
    const pendingScript = makeScript({
        id: 'p-cancel', scopeKind: 'preset', ownerId: 'DefaultPreset', name: 'Cancelable Script',
        contentSha256: 'sha-cancel', approvedSha256: null,
    });
    const harness = createHarness([pendingScript]);
    const cancelledError = new Error('Script approval cancelled by user', {
        cause: { Cancelled: 'Script approval cancelled by user' },
    });

    let approvalMode: 'cancel' | 'fail' = 'cancel';
    harness.api.approveScript = async (key) => {
        harness.approvedCalls.push(key);
        if (approvalMode === 'cancel') throw cancelledError;
        throw new Error('Bad request: Script source digest changed');
    };

    render(<ScriptManagerApp {...harness.options} />);
    await screen.findByRole('heading', { level: 3, name: 'Cancelable Script' });

    fireEvent.click(screen.getByRole('button', { name: 'Approve & Run' }));
    await waitFor(() => expect(harness.approvedCalls).toHaveLength(1));
    await waitFor(() => { expect(screen.getByRole('button', { name: 'Approve & Run' }).hasAttribute('disabled')).toBe(false); });
    expect(screen.queryByRole('alert')).toBeNull();
    expect(screen.queryByRole('status')).toBeNull();

    // Runtime-inactive path (direct api.approveScript) also treats Cancelled silently.
    cleanup();
    render(<ScriptManagerApp {...harness.options} runtime={null} />);
    await screen.findByRole('heading', { level: 3, name: 'Cancelable Script' });
    fireEvent.click(screen.getByRole('button', { name: 'Approve & Run' }));
    await waitFor(() => expect(harness.approvedCalls).toHaveLength(2));
    await waitFor(() => { expect(screen.getByRole('button', { name: 'Approve & Run' }).hasAttribute('disabled')).toBe(false); });
    expect(screen.queryByRole('alert')).toBeNull();

    // Real (non-cancelled) approval errors still surface in the alert banner.
    approvalMode = 'fail';
    fireEvent.click(screen.getByRole('button', { name: 'Approve & Run' }));
    await waitFor(() => { expect(screen.getByRole('alert').textContent).toContain('Script source digest changed'); });
});

test('ScriptActionBar and mountScriptActionBar silently ignore Cancelled approval rejections and surface real errors', async () => {
    const pendingScript = makeScript({
        id: 'bar-pending', scopeKind: 'character', ownerId: 'Alice', name: 'Pending HUD',
        contentSha256: 'sha-pending-hud', approvedSha256: null,
    });
    const pendingSnapshot: ScopedScriptRuntimeSnapshot = {
        activeScripts: [pendingScript], pendingApprovals: [pendingScript], visibleButtons: [], violations: [],
    };
    const cancelledError = new Error('Script approval cancelled by user', {
        cause: { Cancelled: 'Script approval cancelled by user' },
    });

    const unhandled: unknown[] = [];
    const onUnhandledRejection = (event: PromiseRejectionEvent) => { unhandled.push(event.reason); };
    window.addEventListener('unhandledrejection', onUnhandledRejection);

    const mount = document.createElement('div');
    document.body.append(mount);
    let approveCalls = 0;
    const handle = mountScriptActionBar(mount, {
        getSnapshot: () => pendingSnapshot,
        triggerButton: () => true,
        approveScript: async () => { approveCalls += 1; throw cancelledError; },
        revokeScriptApproval: async () => pendingSnapshot,
        clearViolations: () => {},
        subscribe: () => () => {},
    });

    try {
        const approveBtn = await waitFor(() => within(mount).getByRole('button', { name: 'Approve & Run' }));
        fireEvent.click(approveBtn);
        await waitFor(() => expect(approveCalls).toBe(1));
        await new Promise((resolve) => setTimeout(resolve, 20));
        expect(within(mount).queryByRole('alert')).toBeNull();
        expect(unhandled).toHaveLength(0);
    } finally {
        handle.unmount();
        mount.remove();
    }

    let mode: 'cancel' | 'fail' = 'cancel';
    let directCalls = 0;
    try {
        render(
            <ScriptActionBar
                snapshot={pendingSnapshot}
                onTriggerButton={() => {}}
                onApproveScript={async () => {
                    directCalls += 1;
                    if (mode === 'cancel') throw cancelledError;
                    throw new Error('Digest mismatch');
                }}
            />,
        );
        fireEvent.click(screen.getByRole('button', { name: 'Approve & Run' }));
        await waitFor(() => expect(directCalls).toBe(1));
        await new Promise((resolve) => setTimeout(resolve, 20));
        expect(screen.queryByRole('alert')).toBeNull();
        expect(unhandled).toHaveLength(0);

        mode = 'fail';
        fireEvent.click(screen.getByRole('button', { name: 'Approve & Run' }));
        await waitFor(() => { expect(screen.getByRole('alert').textContent).toContain('Digest mismatch'); });
        fireEvent.click(screen.getByRole('button', { name: 'Dismiss' }));
        expect(screen.queryByRole('alert')).toBeNull();
    } finally {
        window.removeEventListener('unhandledrejection', onUnhandledRejection);
    }
});
