import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, expect, test } from '@rstest/core';

import { NativeShellApp } from '../NativeShellApp.tsx';
import { createPreviewFixtureState, createPreviewShellClient } from '../ipc/previewFixture.ts';
import { createNativeShellStore } from '../store/shellStore.ts';
import type { NativeShellClient, NativeSyncStatus } from '../types.ts';

afterEach(() => {
    cleanup();
    delete document.documentElement.dataset.ttTheme;
});

async function openSettingsSync(client: NativeShellClient) {
    render(<NativeShellApp client={client} />);
    await waitFor(() => {
        expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy();
    });
    fireEvent.click(screen.getByRole('button', { name: 'Settings & Sync' }));
    const lanRegion = await screen.findByRole('region', { name: 'LAN Sync Operations' });
    await waitFor(() => {
        expect(lanRegion.textContent).toContain('iPad Pro Studio');
    });
    const ipadRow = lanRegion.querySelector<HTMLElement>('[data-tt-lan-device="lan-dev-ipad"]');
    if (!ipadRow) throw new Error('Expected paired LAN device row lan-dev-ipad');
    return { lanRegion, ipadRow };
}

test('R3-P1-02: LAN Incremental Pull executes directly when live syncMode is Incremental', async () => {
    const sharedState = createPreviewFixtureState();
    sharedState.syncStatus.syncMode = 'Incremental';
    const baseClient = createPreviewShellClient({ state: sharedState });
    const lanCalls: Array<{ direction: 'pull' | 'push'; deviceId: string }> = [];
    const client: NativeShellClient = {
        ...baseClient,
        runLanSync: (input) => {
            lanCalls.push({ direction: input.direction, deviceId: input.deviceId });
            return baseClient.runLanSync(input);
        },
    };

    const { lanRegion, ipadRow } = await openSettingsSync(client);
    expect(lanRegion.textContent).toContain('Mode: Incremental');

    fireEvent.click(within(ipadRow).getByRole('button', { name: 'Pull' }));
    await waitFor(() => {
        expect(lanCalls).toEqual([{ direction: 'pull', deviceId: 'lan-dev-ipad' }]);
        expect(within(lanRegion).getByRole('status').textContent).toContain('LAN Sync Pull completed');
    });
    expect(within(lanRegion).queryByRole('group', { name: 'Confirm LAN Mirror Pull' })).toBeNull();
});

test('R3-P1-02: LAN Mirror Pull refreshes live mode, gates behind inline confirmation, supports cancel & mutual exclusion, and executes only on confirm', async () => {
    const sharedState = createPreviewFixtureState();
    sharedState.syncStatus.syncMode = 'Incremental';
    const baseClient = createPreviewShellClient({ state: sharedState });
    const lanCalls: Array<{ direction: 'pull' | 'push'; deviceId: string }> = [];
    const client: NativeShellClient = {
        ...baseClient,
        runLanSync: (input) => {
            lanCalls.push({ direction: input.direction, deviceId: input.deviceId });
            return baseClient.runLanSync(input);
        },
    };

    const { lanRegion, ipadRow } = await openSettingsSync(client);
    expect(lanRegion.textContent).toContain('Mode: Incremental');

    // Flip backend effective mode to Mirror AFTER initial render to prove live mode verification before Pull.
    sharedState.syncStatus.syncMode = 'Mirror';

    fireEvent.click(within(ipadRow).getByRole('button', { name: 'Pull' }));
    const confirmBar = await within(ipadRow).findByRole('group', { name: 'Confirm LAN Mirror Pull' });
    expect(lanCalls).toHaveLength(0);
    expect(lanRegion.textContent).toContain('Mode: Mirror');
    expect(confirmBar.textContent).toContain('LAN Mirror Pull from');
    expect(confirmBar.textContent).toContain('iPad Pro Studio');
    expect(confirmBar.textContent).toContain('lan-dev-ipad');
    expect(confirmBar.textContent).toMatch(/overwrite or delete divergent local workspace data/i);

    fireEvent.click(within(confirmBar).getByRole('button', { name: 'Cancel' }));
    expect(within(ipadRow).queryByRole('group', { name: 'Confirm LAN Mirror Pull' })).toBeNull();
    expect(lanCalls).toHaveLength(0);

    // Mutual exclusion with inline Remove confirmation.
    fireEvent.click(within(ipadRow).getByRole('button', { name: 'Pull' }));
    await within(ipadRow).findByRole('group', { name: 'Confirm LAN Mirror Pull' });
    fireEvent.click(within(ipadRow).getByRole('button', { name: 'Remove' }));
    expect(within(ipadRow).queryByRole('group', { name: 'Confirm LAN Mirror Pull' })).toBeNull();
    expect(within(ipadRow).getByRole('button', { name: 'Confirm Remove' })).toBeTruthy();

    fireEvent.click(within(ipadRow).getByRole('button', { name: 'Pull' }));
    const confirmBar2 = await within(ipadRow).findByRole('group', { name: 'Confirm LAN Mirror Pull' });
    expect(within(ipadRow).queryByRole('button', { name: 'Confirm Remove' })).toBeNull();
    expect(lanCalls).toHaveLength(0);

    fireEvent.click(within(confirmBar2).getByRole('button', { name: 'Confirm LAN Mirror Pull' }));
    await waitFor(() => {
        expect(lanCalls).toEqual([{ direction: 'pull', deviceId: 'lan-dev-ipad' }]);
        expect(within(lanRegion).getByRole('status').textContent).toContain('LAN Sync Pull completed');
    });
});

test('R3-P1-02: LAN Pull fails closed when live sync mode query rejects, reports lan_get_status error, or returns an unrecognized mode', async () => {
    const sharedState = createPreviewFixtureState();
    const baseClient = createPreviewShellClient({ state: sharedState });
    const lanCalls: Array<{ direction: 'pull' | 'push'; deviceId: string }> = [];
    let statusOverride: (() => Promise<NativeSyncStatus>) | null = null;
    const client: NativeShellClient = {
        ...baseClient,
        getSyncStatus: () => (statusOverride ? statusOverride() : baseClient.getSyncStatus()),
        runLanSync: (input) => {
            lanCalls.push({ direction: input.direction, deviceId: input.deviceId });
            return baseClient.runLanSync(input);
        },
    };

    const { lanRegion, ipadRow } = await openSettingsSync(client);

    // Case A: getSyncStatus() rejects.
    statusOverride = () => Promise.reject(new Error('IPC socket disconnected'));
    fireEvent.click(within(ipadRow).getByRole('button', { name: 'Pull' }));
    await waitFor(() => {
        const alert = within(lanRegion).getByRole('alert');
        expect(alert.textContent).toContain('Unable to verify effective LAN sync mode');
        expect(alert.textContent).toContain('IPC socket disconnected');
        expect(alert.textContent).toContain('LAN Pull was aborted');
    });
    expect(lanCalls).toHaveLength(0);

    // Case B: getSyncStatus() reports syncMode: null with lan_get_status queryError.
    statusOverride = async () => ({
        ...(await baseClient.getSyncStatus()),
        syncMode: null,
        queryError: 'lan_get_status: daemon offline',
    });
    fireEvent.click(within(ipadRow).getByRole('button', { name: 'Pull' }));
    await waitFor(() => {
        const alert = within(lanRegion).getByRole('alert');
        expect(alert.textContent).toContain('lan_get_status: daemon offline');
        expect(alert.textContent).toContain('LAN Pull was aborted');
    });
    expect(lanCalls).toHaveLength(0);

    // Case C: getSyncStatus() returns an unrecognized syncMode.
    statusOverride = async () => ({
        ...(await baseClient.getSyncStatus()),
        syncMode: 'UnexpectedMode',
        queryError: null,
    });
    fireEvent.click(within(ipadRow).getByRole('button', { name: 'Pull' }));
    await waitFor(() => {
        const alert = within(lanRegion).getByRole('alert');
        expect(alert.textContent).toContain('Unrecognized LAN sync mode "UnexpectedMode"');
        expect(alert.textContent).toContain('LAN Pull was aborted');
    });
    expect(lanCalls).toHaveLength(0);
    expect(within(lanRegion).queryByRole('status')).toBeNull();
});

test('R3-P1-02: LAN Push always requires remote-pull confirmation even when local syncMode is Incremental', async () => {
    const sharedState = createPreviewFixtureState();
    sharedState.syncStatus.syncMode = 'Incremental';
    const baseClient = createPreviewShellClient({ state: sharedState });
    const lanCalls: Array<{ direction: 'pull' | 'push'; deviceId: string }> = [];
    const client: NativeShellClient = {
        ...baseClient,
        runLanSync: (input) => {
            lanCalls.push({ direction: input.direction, deviceId: input.deviceId });
            return baseClient.runLanSync(input);
        },
    };

    const { lanRegion, ipadRow } = await openSettingsSync(client);
    expect(lanRegion.textContent).toContain('Mode: Incremental');

    fireEvent.click(within(ipadRow).getByRole('button', { name: 'Push' }));
    const confirmBar = await within(ipadRow).findByRole('group', { name: 'Confirm LAN Push' });
    expect(lanCalls).toHaveLength(0);
    expect(confirmBar.textContent).toContain('LAN Push (Remote Pull Request) to');
    expect(confirmBar.textContent).toContain('iPad Pro Studio');
    expect(confirmBar.textContent).toContain('lan-dev-ipad');
    expect(confirmBar.textContent).toMatch(/peer will apply its own effective sync mode/i);
    expect(confirmBar.textContent).toMatch(/exact overwrite policy/i);

    fireEvent.click(within(confirmBar).getByRole('button', { name: 'Cancel' }));
    expect(within(ipadRow).queryByRole('group', { name: 'Confirm LAN Push' })).toBeNull();
    expect(lanCalls).toHaveLength(0);

    fireEvent.click(within(ipadRow).getByRole('button', { name: 'Push' }));
    const confirmBar2 = await within(ipadRow).findByRole('group', { name: 'Confirm LAN Push' });
    fireEvent.click(within(confirmBar2).getByRole('button', { name: 'Confirm LAN Push' }));
    await waitFor(() => {
        expect(lanCalls).toEqual([{ direction: 'push', deviceId: 'lan-dev-ipad' }]);
        expect(within(lanRegion).getByRole('status').textContent).toContain('LAN Sync Push completed');
    });
});

test('R3-P2-01: Post-sync Pull surfaces strict refreshAgentAndMcp and degraded bootstrap failures while keeping normal background refresh tolerant', async () => {
    // Case A: listAgentProfiles() rejects after Pull -> refreshAgentAndMcp({ strict: true }) surfaces role="alert" (no green role="status").
    const sharedStateA = createPreviewFixtureState();
    const baseClientA = createPreviewShellClient({ state: sharedStateA });
    let failProfilesAfterPull = false;
    let profileCallsAfterPull = 0;
    const clientA: NativeShellClient = {
        ...baseClientA,
        runLanSync: async (input) => {
            const res = await baseClientA.runLanSync(input);
            failProfilesAfterPull = true;
            profileCallsAfterPull = 0;
            return res;
        },
        listAgentProfiles: () => {
            if (failProfilesAfterPull) {
                profileCallsAfterPull += 1;
                // Succeed on bootstrap's first call so strict refreshAgentAndMcp specifically catches the failure.
                if (profileCallsAfterPull >= 2) {
                    return Promise.reject(new Error('Agent profile catalog corrupted'));
                }
            }
            return baseClientA.listAgentProfiles();
        },
    };

    const { lanRegion: lanRegionA, ipadRow: ipadRowA } = await openSettingsSync(clientA);
    fireEvent.click(within(ipadRowA).getByRole('button', { name: 'Pull' }));
    await waitFor(() => {
        const alert = within(lanRegionA).getByRole('alert');
        expect(alert.textContent).toContain('Sync completed, but local workspace refresh failed:');
        expect(alert.textContent).toContain('agentAndMcp:');
        expect(alert.textContent).toContain('agentProfiles: Agent profile catalog corrupted');
    });
    expect(within(lanRegionA).queryByRole('status')).toBeNull();
    cleanup();

    // Case B: bootstrap({ force: true }) finishes degraded (listMcpServers fails only during forced bootstrap) -> surfaced in role="alert".
    const sharedStateB = createPreviewFixtureState();
    const baseClientB = createPreviewShellClient({ state: sharedStateB });
    let failBootstrapMcpOnce = false;
    const clientB: NativeShellClient = {
        ...baseClientB,
        runLanSync: async (input) => {
            const res = await baseClientB.runLanSync(input);
            failBootstrapMcpOnce = true;
            return res;
        },
        listMcpServers: () => {
            if (failBootstrapMcpOnce) {
                failBootstrapMcpOnce = false;
                return Promise.reject(new Error('MCP registry busy during bootstrap'));
            }
            return baseClientB.listMcpServers();
        },
    };

    const { lanRegion: lanRegionB, ipadRow: ipadRowB } = await openSettingsSync(clientB);
    fireEvent.click(within(ipadRowB).getByRole('button', { name: 'Pull' }));
    await waitFor(() => {
        const alert = within(lanRegionB).getByRole('alert');
        expect(alert.textContent).toContain('Sync completed, but local workspace refresh failed:');
        expect(alert.textContent).toContain('bootstrap degraded:');
        expect(alert.textContent).toContain('mcpServers: MCP registry busy during bootstrap');
    });
    expect(within(lanRegionB).queryByRole('status')).toBeNull();
    cleanup();

    // Case C: Normal non-strict store.refreshAgentAndMcp() stays fault-tolerant and preserves partial updates.
    const sharedStateC = createPreviewFixtureState();
    const baseClientC = createPreviewShellClient({ state: sharedStateC });
    let rejectProfiles = false;
    const clientC: NativeShellClient = {
        ...baseClientC,
        listAgentProfiles: () => (rejectProfiles ? Promise.reject(new Error('Background profile timeout')) : baseClientC.listAgentProfiles()),
    };
    const storeC = createNativeShellStore(clientC);
    await storeC.bootstrap();
    const initialProfiles = storeC.getSnapshot().agentProfiles;
    sharedStateC.agentRuns.unshift({
        runId: 'run_bg_refresh_ok',
        profileId: 'story-director',
        status: 'completed',
        createdAtMs: Date.now(),
        summary: 'Background run synced cleanly',
    });
    rejectProfiles = true;

    await expect(storeC.refreshAgentAndMcp()).resolves.toBeUndefined();
    expect(storeC.getSnapshot().agentProfiles).toEqual(initialProfiles);
    expect(storeC.getSnapshot().agentRuns.some((r) => r.runId === 'run_bg_refresh_ok')).toBe(true);
    await expect(storeC.refreshAgentAndMcp({ strict: true })).rejects.toThrow('agentProfiles: Background profile timeout');
});
