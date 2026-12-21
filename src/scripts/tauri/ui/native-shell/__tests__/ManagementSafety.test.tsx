import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, expect, test } from '@rstest/core';

import { NativeShellApp } from '../NativeShellApp.tsx';
import { createPreviewFixtureState, createPreviewShellClient } from '../ipc/previewFixture.ts';
import { createNativeShellStore } from '../store/shellStore.ts';
import type { LlmConnectionConfig, NativeShellClient, NativeShellStore } from '../types.ts';

afterEach(() => {
    cleanup();
    delete document.documentElement.dataset.ttTheme;
});

test('R2-P1-01: LlmConnectionPanel preserves unlisted chatCompletionSource and advanced config fields losslessly on edit', async () => {
    const sharedState = createPreviewFixtureState();
    const mistralConfig: LlmConnectionConfig = {
        schemaVersion: 2,
        kind: 'tauritavern.llmConnection',
        id: 'conn-mistral',
        displayName: 'Mistral EU',
        description: 'European Mistral cluster',
        provider: {
            chatCompletionSource: 'mistralai',
            customApiFormat: 'openai_compat',
        },
        endpoint: {
            baseUrl: 'https://api.mistral.ai/v1',
            sourceSpecific: { region: 'eu' },
        },
        auth: {
            secretRef: { key: 'api_key_mistralai', id: 'sec-mistral-1', labelSnapshot: 'Mistral EU' },
        },
        routing: {
            reverseProxy: { url: 'https://proxy.example' },
        },
        adapterHints: {
            customIncludeHeaders: '{"X-Test":"1"}',
        },
        capabilities: {
            streaming: 'enabled',
            toolCalling: 'native',
        },
    };
    sharedState.llmConnections.unshift({
        id: mistralConfig.id,
        name: mistralConfig.displayName,
        source: 'mistralai',
        apiFormat: 'openai_compat',
        description: mistralConfig.description ?? '',
        endpoint: mistralConfig.endpoint?.baseUrl ?? null,
        statusLabel: 'Configured',
    });
    sharedState.llmConnectionConfigs.set(mistralConfig.id, mistralConfig);

    const baseClient = createPreviewShellClient({ state: sharedState });
    const savedCalls: Array<{
        config: LlmConnectionConfig;
        options: { createOnly?: boolean; secret?: { key: string; value: string; label?: string } } | undefined;
    }> = [];
    let writeSecretCount = 0;
    const wrappedClient: NativeShellClient = {
        ...baseClient,
        loadLlmConnection: (id) => (id === 'conn-mistral' ? Promise.resolve(structuredClone(mistralConfig)) : baseClient.loadLlmConnection(id)),
        writeSecret: (input) => {
            writeSecretCount += 1;
            return baseClient.writeSecret(input);
        },
        saveLlmConnection: (config, options) => {
            savedCalls.push({ config: structuredClone(config), options });
            return baseClient.saveLlmConnection(config, options);
        },
    };

    render(<NativeShellApp client={wrappedClient} />);
    await waitFor(() => {
        expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole('button', { name: 'Agent & MCP Studio' }));
    const studio = await screen.findByRole('region', { name: 'Agent, MCP, and LLM Connections Studio' });
    await waitFor(() => {
        expect(studio.textContent).toContain('Mistral EU');
    });

    const mistralItem = screen.getByText('Mistral EU').closest('li');
    expect(mistralItem).toBeTruthy();
    fireEvent.click(within(mistralItem as HTMLElement).getByRole('button', { name: 'Edit' }));

    const editForm = await screen.findByRole('form', { name: 'Edit LLM Connection' });
    const providerSelect = within(editForm).getByLabelText<HTMLSelectElement>('Provider');
    expect(providerSelect.value).toBe('mistralai');
    expect(within(providerSelect).getByRole('option', { name: 'mistralai (preserved)' })).toBeTruthy();
    expect(within(editForm).getByLabelText<HTMLInputElement>('Connection ID *').disabled).toBe(true);

    const preservedSummary = within(editForm).getByLabelText('Preserved advanced configuration');
    expect(preservedSummary.textContent).toContain('sourceSpecific');
    expect(preservedSummary.textContent).toContain('routing');
    expect(preservedSummary.textContent).toContain('adapterHints');
    expect(preservedSummary.textContent).toContain('capabilities');

    fireEvent.change(within(editForm).getByLabelText('Display Name *'), { target: { value: 'Mistral EU Primary' } });
    fireEvent.click(within(editForm).getByRole('button', { name: 'Save Connection' }));

    await waitFor(() => {
        expect(savedCalls).toHaveLength(1);
    });
    expect(writeSecretCount).toBe(0);
    expect(savedCalls[0]?.options).toBeUndefined();
    expect(savedCalls[0]?.config).toEqual({
        schemaVersion: 2,
        kind: 'tauritavern.llmConnection',
        id: 'conn-mistral',
        displayName: 'Mistral EU Primary',
        description: 'European Mistral cluster',
        provider: {
            chatCompletionSource: 'mistralai',
            customApiFormat: 'openai_compat',
        },
        endpoint: {
            baseUrl: 'https://api.mistral.ai/v1',
            sourceSpecific: { region: 'eu' },
        },
        auth: {
            secretRef: { key: 'api_key_mistralai', id: 'sec-mistral-1', labelSnapshot: 'Mistral EU' },
        },
        routing: {
            reverseProxy: { url: 'https://proxy.example' },
        },
        adapterHints: {
            customIncludeHeaders: '{"X-Test":"1"}',
        },
        capabilities: {
            streaming: 'enabled',
            toolCalling: 'native',
        },
    });
});

test('R2-P1-02: Create mode blocks duplicate IDs before writing secrets and uses createOnly for new connections', async () => {
    const sharedState = createPreviewFixtureState();
    const baseClient = createPreviewShellClient({ state: sharedState });
    const hiddenExisting: LlmConnectionConfig = {
        schemaVersion: 1,
        kind: 'tauritavern.llmConnection',
        id: 'claude-main',
        displayName: 'Backend Only Claude',
        provider: { chatCompletionSource: 'claude' },
        endpoint: {},
        auth: {},
    };
    const originalClaude = structuredClone(sharedState.llmConnectionConfigs.get('conn-claude'));
    const loadedIds: string[] = [];
    let writeSecretCount = 0;
    const savedCalls: Array<{
        id: string;
        auth: LlmConnectionConfig['auth'];
        options: { createOnly?: boolean; secret?: { key: string; value: string; label?: string } } | undefined;
    }> = [];

    const wrappedClient: NativeShellClient = {
        ...baseClient,
        loadLlmConnection: (id) => {
            loadedIds.push(id);
            if (id === 'claude-main') return Promise.resolve(structuredClone(hiddenExisting));
            return baseClient.loadLlmConnection(id);
        },
        writeSecret: (input) => {
            writeSecretCount += 1;
            return baseClient.writeSecret(input);
        },
        saveLlmConnection: (config, options) => {
            savedCalls.push({ id: config.id, auth: structuredClone(config.auth), options: options ? structuredClone(options) : undefined });
            return baseClient.saveLlmConnection(config, options);
        },
    };

    render(<NativeShellApp client={wrappedClient} />);
    await waitFor(() => {
        expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole('button', { name: 'Agent & MCP Studio' }));
    const studio = await screen.findByRole('region', { name: 'Agent, MCP, and LLM Connections Studio' });
    fireEvent.click(within(studio).getByRole('button', { name: '+ New Connection' }));

    const createForm = await screen.findByRole('form', { name: 'Create LLM Connection' });
    fireEvent.change(within(createForm).getByLabelText('Display Name *'), { target: { value: 'Overwrite Attempt' } });
    fireEvent.change(within(createForm).getByLabelText('Connection ID *'), { target: { value: 'conn-claude' } });
    fireEvent.change(within(createForm).getByLabelText(/API Key/i), { target: { value: 'sk-should-never-write-1' } });
    fireEvent.click(within(createForm).getByRole('button', { name: 'Save Connection' }));

    await waitFor(() => {
        const alert = within(studio).getByRole('alert');
        expect(alert.textContent).toContain('Connection ID "conn-claude" already exists.');
    });
    expect(writeSecretCount).toBe(0);
    expect(savedCalls).toHaveLength(0);
    expect(sharedState.llmConnectionConfigs.get('conn-claude')).toEqual(originalClaude);

    // Backend-only duplicate (not in state.llmConnections) must still be caught by loadLlmConnection BEFORE writeSecret.
    fireEvent.change(within(createForm).getByLabelText('Connection ID *'), { target: { value: 'claude-main' } });
    fireEvent.change(within(createForm).getByLabelText(/API Key/i), { target: { value: 'sk-should-never-write-2' } });
    fireEvent.click(within(createForm).getByRole('button', { name: 'Save Connection' }));

    await waitFor(() => {
        const alert = within(studio).getByRole('alert');
        expect(alert.textContent).toContain('Connection ID "claude-main" already exists.');
    });
    expect(loadedIds).toContain('claude-main');
    expect(writeSecretCount).toBe(0);
    expect(savedCalls).toHaveLength(0);

    // Brand-new ID succeeds in a single atomic saveLlmConnection call (0 separate writeSecret calls).
    fireEvent.change(within(createForm).getByLabelText('Connection ID *'), { target: { value: 'openai-fresh' } });
    fireEvent.click(within(createForm).getByRole('button', { name: 'Save Connection' }));

    await waitFor(() => {
        expect(savedCalls).toHaveLength(1);
    });
    expect(writeSecretCount).toBe(0);
    expect(savedCalls[0]).toEqual({
        id: 'openai-fresh',
        auth: {},
        options: {
            createOnly: true,
            secret: {
                key: 'api_key_openai',
                value: 'sk-should-never-write-2',
                label: 'Overwrite Attempt',
            },
        },
    });
    const savedFreshConfig = sharedState.llmConnectionConfigs.get('openai-fresh');
    const activeOpenAiSecret = (sharedState.secrets['api_key_openai'] ?? []).find((entry) => entry.active);
    expect(activeOpenAiSecret).toBeTruthy();
    expect(savedFreshConfig?.auth.secretRef).toEqual({
        key: 'api_key_openai',
        id: activeOpenAiSecret?.id,
        labelSnapshot: 'Overwrite Attempt',
    });
});

test('R3-P1-01: LlmConnectionPanel saves secrets atomically (0 writeSecret calls) and leaves active secrets untouched on concurrent create conflict', async () => {
    const sharedState = createPreviewFixtureState();
    sharedState.secrets['api_key_openai'] = [
        { id: 'sec-openai-existing', value: '*******old', label: 'Existing Active OpenAI', active: true },
    ];
    const raceExisting: LlmConnectionConfig = {
        schemaVersion: 1,
        kind: 'tauritavern.llmConnection',
        id: 'race-openai',
        displayName: 'Concurrent Winner',
        provider: { chatCompletionSource: 'openai' },
        endpoint: {},
        auth: { secretRef: { key: 'api_key_openai', id: 'sec-openai-existing', labelSnapshot: 'Existing Active OpenAI' } },
    };
    sharedState.llmConnectionConfigs.set(raceExisting.id, structuredClone(raceExisting));
    const secretsSnapshotBeforeRace = structuredClone(sharedState.secrets);

    const baseClient = createPreviewShellClient({ state: sharedState });
    let writeSecretCount = 0;
    const savedCalls: Array<{
        id: string;
        auth: LlmConnectionConfig['auth'];
        options: { createOnly?: boolean; secret?: { key: string; value: string; label?: string } } | undefined;
    }> = [];

    const wrappedClient: NativeShellClient = {
        ...baseClient,
        // Simulate concurrent race: pre-check misses `race-openai`, then atomic backend save hits Conflict.
        loadLlmConnection: (id) => (id === 'race-openai' ? Promise.resolve(null) : baseClient.loadLlmConnection(id)),
        writeSecret: (input) => {
            writeSecretCount += 1;
            return baseClient.writeSecret(input);
        },
        saveLlmConnection: (config, options) => {
            savedCalls.push({
                id: config.id,
                auth: structuredClone(config.auth),
                options: options ? structuredClone(options) : undefined,
            });
            return baseClient.saveLlmConnection(config, options);
        },
    };

    render(<NativeShellApp client={wrappedClient} />);
    await waitFor(() => {
        expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole('button', { name: 'Agent & MCP Studio' }));
    const studio = await screen.findByRole('region', { name: 'Agent, MCP, and LLM Connections Studio' });
    fireEvent.click(within(studio).getByRole('button', { name: '+ New Connection' }));

    const createForm = await screen.findByRole('form', { name: 'Create LLM Connection' });
    fireEvent.change(within(createForm).getByLabelText('Display Name *'), { target: { value: 'Race Loser' } });
    fireEvent.change(within(createForm).getByLabelText('Connection ID *'), { target: { value: 'race-openai' } });
    fireEvent.change(within(createForm).getByLabelText(/API Key/i), { target: { value: 'sk-race-secret-rollback' } });
    fireEvent.click(within(createForm).getByRole('button', { name: 'Save Connection' }));

    await waitFor(() => {
        const alert = within(studio).getByRole('alert');
        expect(alert.textContent).toMatch(/already exists|conflict/i);
    });

    // Zero separate writeSecret calls, and existing active secret slot must remain 100% untouched!
    expect(writeSecretCount).toBe(0);
    expect(savedCalls).toHaveLength(1);
    expect(savedCalls[0]).toEqual({
        id: 'race-openai',
        auth: {},
        options: {
            createOnly: true,
            secret: {
                key: 'api_key_openai',
                value: 'sk-race-secret-rollback',
                label: 'Race Loser',
            },
        },
    });
    expect(sharedState.secrets).toEqual(secretsSnapshotBeforeRace);
    expect(sharedState.llmConnectionConfigs.get('race-openai')).toEqual(raceExisting);

    // Succeed with a unique ID -> still 0 writeSecret calls, atomic create binds new active secret.
    fireEvent.change(within(createForm).getByLabelText('Display Name *'), { target: { value: 'Atomic OpenAI' } });
    fireEvent.change(within(createForm).getByLabelText('Connection ID *'), { target: { value: 'atomic-openai' } });
    fireEvent.change(within(createForm).getByLabelText(/API Key/i), { target: { value: 'sk-atomic-create-key' } });
    fireEvent.click(within(createForm).getByRole('button', { name: 'Save Connection' }));

    await waitFor(() => {
        expect(savedCalls).toHaveLength(2);
    });
    expect(writeSecretCount).toBe(0);
    expect(savedCalls[1]).toEqual({
        id: 'atomic-openai',
        auth: {},
        options: {
            createOnly: true,
            secret: {
                key: 'api_key_openai',
                value: 'sk-atomic-create-key',
                label: 'Atomic OpenAI',
            },
        },
    });
    const createdActive = (sharedState.secrets['api_key_openai'] ?? []).find((entry) => entry.active);
    expect(createdActive).toBeTruthy();
    expect(createdActive?.id).not.toBe('sec-openai-existing');
    expect(sharedState.llmConnectionConfigs.get('atomic-openai')?.auth.secretRef).toEqual({
        key: 'api_key_openai',
        id: createdActive?.id,
        labelSnapshot: 'Atomic OpenAI',
    });

    // Edit with a rotated API key -> STILL 0 writeSecret calls, atomic update binds rotated secret.
    await waitFor(() => {
        expect(studio.textContent).toContain('Atomic OpenAI');
    });
    const atomicItem = screen.getByText('Atomic OpenAI').closest('li');
    expect(atomicItem).toBeTruthy();
    fireEvent.click(within(atomicItem as HTMLElement).getByRole('button', { name: 'Edit' }));

    const editForm = await screen.findByRole('form', { name: 'Edit LLM Connection' });
    fireEvent.change(within(editForm).getByLabelText(/API Key/i), { target: { value: 'sk-atomic-edit-rotated' } });
    fireEvent.click(within(editForm).getByRole('button', { name: 'Save Connection' }));

    await waitFor(() => {
        expect(savedCalls).toHaveLength(3);
    });
    expect(writeSecretCount).toBe(0);
    expect(savedCalls[2]).toEqual({
        id: 'atomic-openai',
        auth: {},
        options: {
            secret: {
                key: 'api_key_openai',
                value: 'sk-atomic-edit-rotated',
                label: 'Atomic OpenAI',
            },
        },
    });
    const rotatedActive = (sharedState.secrets['api_key_openai'] ?? []).find((entry) => entry.active);
    expect(rotatedActive).toBeTruthy();
    expect(rotatedActive?.id).not.toBe(createdActive?.id);
    expect(sharedState.llmConnectionConfigs.get('atomic-openai')?.auth.secretRef).toEqual({
        key: 'api_key_openai',
        id: rotatedActive?.id,
        labelSnapshot: 'Atomic OpenAI',
    });
});

test('R2-P2-01: Mirror sync requires explicit inline confirmation and surfaces local refresh failures honestly', async () => {
    const sharedState = createPreviewFixtureState();
    const baseClient = createPreviewShellClient({ state: sharedState });
    const ttSyncCalls: Array<{ direction: string; serverDeviceId: string; mode: string }> = [];
    const wrappedClient: NativeShellClient = {
        ...baseClient,
        runTtSync: (input) => {
            ttSyncCalls.push({ direction: input.direction, serverDeviceId: input.serverDeviceId, mode: input.mode });
            return baseClient.runTtSync(input);
        },
    };

    const baseStore = createNativeShellStore(wrappedClient);
    let failNextRefreshActiveChat = false;
    const store: NativeShellStore = {
        ...baseStore,
        refreshActiveChat: () => {
            if (failNextRefreshActiveChat) {
                failNextRefreshActiveChat = false;
                return Promise.reject(new Error('Active chat index locked after pull'));
            }
            return baseStore.refreshActiveChat();
        },
    };

    render(<NativeShellApp client={wrappedClient} store={store} />);
    await waitFor(() => {
        expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy();
    });

    fireEvent.click(screen.getByRole('button', { name: 'Settings & Sync' }));
    const ttRegion = await screen.findByRole('region', { name: 'TT-Sync v2 Cloud and Relay' });
    await waitFor(() => {
        expect(ttRegion.textContent).toContain('Studio Cloud Relay');
    });

    // Incremental mode executes directly without extra confirmation.
    fireEvent.click(within(ttRegion).getByRole('button', { name: 'Pull' }));
    await waitFor(() => {
        expect(within(ttRegion).getByRole('status').textContent).toContain('TT-Sync Pull completed');
    });
    expect(ttSyncCalls).toHaveLength(1);
    expect(ttSyncCalls[0]?.mode).toBe('Incremental');

    // Mirror mode MUST pause behind an inline confirmation bar showing direction, target, and destructive warning.
    fireEvent.change(within(ttRegion).getByLabelText('Sync Mode'), { target: { value: 'Mirror' } });
    fireEvent.click(within(ttRegion).getByRole('button', { name: 'Pull' }));

    const confirmBar = await within(ttRegion).findByRole('group', { name: 'Confirm Mirror Sync' });
    expect(ttSyncCalls).toHaveLength(1);
    expect(confirmBar.textContent).toContain('Pull from');
    expect(confirmBar.textContent).toContain('Studio Cloud Relay');
    expect(confirmBar.textContent).toContain('tt-srv-studio-01');
    expect(confirmBar.textContent).toMatch(/overwrite or delete divergent data/i);

    fireEvent.click(within(confirmBar).getByRole('button', { name: 'Cancel' }));
    expect(within(ttRegion).queryByRole('group', { name: 'Confirm Mirror Sync' })).toBeNull();
    expect(ttSyncCalls).toHaveLength(1);

    // Mirror Push confirmation triggers sync only after explicit Confirm Mirror Push.
    fireEvent.click(within(ttRegion).getByRole('button', { name: 'Push' }));
    const pushBar = await within(ttRegion).findByRole('group', { name: 'Confirm Mirror Sync' });
    expect(pushBar.textContent).toContain('Push to');
    expect(ttSyncCalls).toHaveLength(1);
    fireEvent.click(within(pushBar).getByRole('button', { name: 'Confirm Mirror Push' }));
    await waitFor(() => {
        expect(ttSyncCalls).toHaveLength(2);
        expect(within(ttRegion).getByRole('status').textContent).toContain('TT-Sync Push completed');
    });
    expect(ttSyncCalls[1]).toEqual({ direction: 'push', serverDeviceId: 'tt-srv-studio-01', mode: 'Mirror' });

    // Inject failing refreshActiveChat() during Mirror Pull -> must surface explicit role="alert" warning, NOT clean status.
    failNextRefreshActiveChat = true;
    fireEvent.click(within(ttRegion).getByRole('button', { name: 'Pull' }));
    const pullBar = await within(ttRegion).findByRole('group', { name: 'Confirm Mirror Sync' });
    fireEvent.click(within(pullBar).getByRole('button', { name: 'Confirm Mirror Pull' }));

    await waitFor(() => {
        expect(ttSyncCalls).toHaveLength(3);
        const alert = within(ttRegion).getByRole('alert');
        expect(alert.textContent).toContain('Sync completed, but local workspace refresh failed:');
        expect(alert.textContent).toContain('Active chat index locked after pull');
        expect(alert.textContent).toContain('Reload manually to inspect latest state.');
    });
    expect(within(ttRegion).queryByRole('status')).toBeNull();
});
