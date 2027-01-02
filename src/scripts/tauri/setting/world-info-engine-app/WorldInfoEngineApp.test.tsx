import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, test } from '@rstest/core';

import { WorldInfoEngineApp, mountTauriTavernWorldInfoEngineApp } from './WorldInfoEngineApp';
import {
    validateWorldInfoEngineBoundary,
    type ChatStateVersion,
    type WorldCompilerCompileResult,
    type WorldCompilerStatus,
    type WorldInfoBook,
    type WorldInfoEntry,
    type WorldInfoEntryRef,
    type WorldInfoEngineOptions,
    type WorldInfoGlobalLoadout,
} from './WorldInfoEngineContract';

afterEach(cleanup);

function makeEntry(overrides: Partial<WorldInfoEntry> = {}): WorldInfoEntry {
    return {
        id: 7,
        bookName: 'Lore',
        entryKey: 'Lore#7',
        uid: 7,
        displayOrder: 100,
        comment: 'Dragon in the north',
        content: 'Long original text about the ancient northern dragon.',
        contentSha256: 'sha-v2',
        tokenCount: 300,
        l0Line: 'Dragon in the north',
        l1Card: 'Dragon summary',
        l1Source: 'auto',
        l1ContentSha256: 'sha-v1',
        disabled: false,
        constant: false,
        vectorized: false,
        selective: false,
        selectiveLogic: 'AndAny',
        keys: ['dragon', 'north'],
        keysText: 'dragon, north',
        secondaryKeys: [],
        position: 0,
        depth: 4,
        role: 0,
        outletName: '',
        probability: 100,
        useProbability: false,
        ignoreBudget: false,
        scanDepth: null,
        caseSensitive: null,
        matchWholeWords: null,
        excludeRecursion: false,
        preventRecursion: false,
        delayUntilRecursion: 0,
        sticky: null,
        cooldown: null,
        delay: null,
        inclusionGroup: '',
        groupOverride: false,
        groupWeight: 100,
        useGroupScoring: null,
        triggers: [],
        characterFilter: null,
        decorators: [],
        matchSourcesMask: 0,
        updatedAtMs: 1_700_000_000_000,
        ...overrides,
    };
}

function makeBook(name: string, entryCount = 1, constantTokens = 0): WorldInfoBook {
    return {
        name,
        displayName: name,
        entryCount,
        constantTokens,
        revision: 1,
        updatedAtMs: 1_700_000_000_000,
    };
}

function createHarness(overrides: {
    initialBook?: string;
    books?: WorldInfoBook[];
    entriesByBook?: Record<string, WorldInfoEntry[]>;
    activeBooks?: string[];
    loadouts?: WorldInfoGlobalLoadout[];
    noActiveChat?: boolean;
    compilerStatus?: WorldCompilerStatus;
    omitCompilerApi?: boolean;
} = {}) {
    const books = overrides.books ?? [makeBook('Lore', 2, 0), makeBook('SideQuest', 1, 420)];
    const defaultEntries: Record<string, WorldInfoEntry[]> = overrides.entriesByBook ?? {
        Lore: [
            makeEntry(),
            makeEntry({
                id: 8,
                uid: 8,
                entryKey: 'Lore#8',
                comment: 'Empty Dynamic',
                content: 'No keys here',
                contentSha256: 'sha-empty',
                l1ContentSha256: 'sha-empty',
                tokenCount: 140,
                constant: false,
                keys: [],
                keysText: '',
            }),
        ],
        SideQuest: [
            makeEntry({
                id: 1,
                uid: 1,
                bookName: 'SideQuest',
                entryKey: 'SideQuest#1',
                comment: 'Constant Rule',
                content: 'Always active rule.',
                contentSha256: 'sha-rule',
                l1ContentSha256: 'sha-rule',
                tokenCount: 420,
                constant: true,
                keys: [],
            }),
        ],
    };

    let activeBooks = [...(overrides.activeBooks ?? ['SideQuest'])];
    let savedLoadouts: WorldInfoGlobalLoadout[] = [...(overrides.loadouts ?? [
        { id: 'l1', name: 'Campaign Setup', books: ['Lore', 'MissingBook'], updatedAtMs: 100 },
    ])];

    const calls = {
        listEntriesCalls: [] as string[],
        updatedL1: [] as { bookName: string; uid: number; l1Card: string; source?: string }[],
        openedEntries: [] as WorldInfoEntryRef[],
        copiedTexts: [] as string[],
        savedLoadoutsHistory: [] as WorldInfoGlobalLoadout[][],
        appliedBooksHistory: [] as string[][],
        compilerStatusCalls: [] as (string[] | undefined)[],
        compileBookCalls: [] as { bookName: string; useLlm?: boolean; forceRecompile?: boolean; syncVectors?: boolean }[],
    };

    const makeCompilerStatus = (overridesStatus: Partial<WorldCompilerStatus> = {}): WorldCompilerStatus => ({
        mode: 'compiler_llm',
        embeddingSource: 'remote',
        embeddingModel: 'text-embedding-3-small',
        remoteApiConfigured: true,
        offlineLlmCompileEnabled: true,
        autoVectorIndexEnabled: true,
        backgroundGovernance: {
            totalLlmCalls: 12, totalSucceededEntries: 10, totalFailedEntries: 1,
            totalDeferredBudgetEntries: 2, windowCallsUsed: 4, windowCallsLimit: 20,
            windowTokensUsed: 1500, windowTokensLimit: 50000, activeQuarantinedEntries: 1,
        },
        books: [{
            bookName: 'SideQuest', totalEntries: 10, enabledEntries: 8,
            llmCompiledEntries: 5, localCompiledEntries: 2, uncompiledEntries: 1,
            compiledUnits: 12, vectorizedUnits: 10, bookRole: 'world_setting',
            lastCompiledAtMs: 1_700_000_000_000,
        }],
        ...overridesStatus,
    });
    const compilerStatus = overrides.compilerStatus ?? makeCompilerStatus();

    const version1: ChatStateVersion = {
        workspaceKey: 'chat_123',
        stateId: 'state-001',
        parentStateId: null,
        runId: 'run-alpha',
        contentDigest: 'digest-abc123',
        createdAtMs: 1_700_000_000_000,
        variables: { mood: 'calm', gold: 42 },
        sceneWorkingSet: {
            timedWorldInfo: {
                sticky: { 'Lore#7': 3 },
                cooldown: { 'Lore#8': 2 },
            },
            activeAnchors: ['anchor-citadel'],
            persistentInjects: [
                {
                    id: 'inj-1',
                    content: 'Keep tone atmospheric.',
                    priority: 5,
                    role: 'system',
                    staticPrefix: true,
                },
            ],
        },
        persistManifestJson: null,
    };

    const options: WorldInfoEngineOptions = {
        ...(overrides.initialBook !== undefined ? { initialBook: overrides.initialBook } : {}),
        tr: (key: string) => key,
        engine: {
            listBooks: () => Promise.resolve(books),
            listEntries: (bookName: string) => {
                calls.listEntriesCalls.push(bookName);
                return Promise.resolve(defaultEntries[bookName] ?? []);
            },
            getEntry: (bookName: string, uid: number) => Promise.resolve(
                (defaultEntries[bookName] ?? []).find(item => item.uid === uid) ?? null,
            ),
            updateEntryL1: (payload) => {
                calls.updatedL1.push(payload);
                const list = defaultEntries[payload.bookName] ?? [];
                const found = list.find(item => item.uid === payload.uid) ?? makeEntry({ uid: payload.uid });
                const updated: WorldInfoEntry = {
                    ...found,
                    l1Card: payload.l1Card,
                    l1Source: payload.source ?? 'manual',
                    l1ContentSha256: found.contentSha256,
                };
                return Promise.resolve(updated);
            },
            syncBookVectors: () => Promise.resolve(3),
            syncBookGraph: () => Promise.resolve(2),
            listCatalog: () => Promise.resolve({ total: 0, offset: 0, limit: 20, items: [] }),
            search: (opts) => Promise.resolve({
                query: opts.query,
                hits: [
                    {
                        ref: 'Lore#7',
                        book: 'Lore',
                        uid: 7,
                        comment: 'Dragon in the north',
                        keys: ['dragon'],
                        score: 0.92,
                        sources: ['fts5', 'vector'],
                        l1Card: 'Dragon summary',
                        tokenCount: 300,
                        lineCount: 1,
                    },
                ],
            }),
            readEntries: () => Promise.resolve([]),
            ...(overrides.omitCompilerApi ? {} : {
                getCompilerStatus: (requestedBooks?: string[]) => {
                    calls.compilerStatusCalls.push(requestedBooks);
                    return Promise.resolve(compilerStatus);
                },
                compileBook: (opts) => {
                    calls.compileBookCalls.push(opts);
                    const result: WorldCompilerCompileResult = {
                        bookName: opts.bookName,
                        entriesCompiledLlm: opts.useLlm ? 3 : 0,
                        entriesCompiledLocal: opts.useLlm ? 1 : 4,
                        entriesSkippedCached: opts.forceRecompile ? 0 : 2,
                        unitsProduced: 9,
                        unitVectorsSynced: 9,
                        llmPromptTokens: opts.useLlm ? 800 : 0,
                        llmCompletionTokens: opts.useLlm ? 200 : 0,
                        diagnostics: [],
                    };
                    return Promise.resolve(result);
                },
            }),
        },
        state: {
            listStates: () => Promise.resolve([version1]),
            getState: () => Promise.resolve(version1),
            commitState: () => Promise.resolve(version1),
            pruneUnreachableStates: () => Promise.resolve(0),
            getGlobalVariables: () => Promise.resolve({ worldEpoch: 'Third Age' }),
            setGlobalVariables: () => Promise.resolve(),
            resolveCurrentWorkspaceKey: () => (
                overrides.noActiveChat
                    ? Promise.reject(new Error('No active chat'))
                    : Promise.resolve('chat_123')
            ),
        },
        loadouts: {
            getActiveBooks: () => [...activeBooks],
            listLoadouts: () => savedLoadouts.map(item => ({ ...item, books: [...item.books] })),
            saveLoadouts: (next) => {
                savedLoadouts = next.map(item => ({ ...item, books: [...item.books] }));
                calls.savedLoadoutsHistory.push(savedLoadouts);
                return Promise.resolve(savedLoadouts);
            },
            applyActiveBooks: (requested) => {
                calls.appliedBooksHistory.push([...requested]);
                const known = new Set(books.map(item => item.name));
                const applied = requested.filter(name => known.has(name));
                const missing = requested.filter(name => !known.has(name));
                activeBooks = [...applied];
                return Promise.resolve({ applied, missing });
            },
        },
        actions: {
            openEntry: (ref) => {
                calls.openedEntries.push(ref);
                return Promise.resolve({ opened: true });
            },
            copyText: (text) => {
                calls.copiedTexts.push(text);
                return Promise.resolve();
            },
            reportError: () => {},
            errorText: (error) => (error instanceof Error ? error.message : String(error)),
        },
    };

    return { options, calls };
}

test('boundary validation enforces translator, ports, and mount element', () => {
    const { options } = createHarness();
    expect(() => validateWorldInfoEngineBoundary({})).toThrow('translator is required');
    expect(() => validateWorldInfoEngineBoundary({ tr: (k: string) => k })).toThrow('worldInfo.engine is unavailable');
    expect(() => validateWorldInfoEngineBoundary({ ...options, loadouts: {} })).toThrow('worldInfo.loadouts is unavailable');
    expect(() => validateWorldInfoEngineBoundary({ ...options, actions: {} })).toThrow('worldInfo.actions is unavailable');
    expect(() => mountTauriTavernWorldInfoEngineApp(null, options)).toThrow('mount element is required');
});

test('loadouts tab computes constant tokens, creates, applies with missing notice, and deletes', async () => {
    const { options, calls } = createHarness();
    render(<WorldInfoEngineApp options={options} />);

    // Default tab when initialBook is omitted is Loadouts, and only the active tab sets aria-controls
    const loadoutsTab = screen.getByRole('tab', { name: 'Loadouts' });
    const healthTab = screen.getByRole('tab', { name: 'Health Check' });
    expect(loadoutsTab.getAttribute('aria-selected')).toBe('true');
    expect(loadoutsTab.getAttribute('aria-controls')).toBe('tt-wie-panel-loadouts');
    expect(healthTab.getAttribute('aria-controls')).toBeNull();
    await screen.findByText(/420 constant tokens/);
    expect(calls.listEntriesCalls).toEqual([]);

    // Apply existing loadout that includes a missing book
    fireEvent.click(screen.getByRole('button', { name: 'Apply' }));
    await screen.findByText(/skipped missing: MissingBook/);
    expect(calls.appliedBooksHistory).toEqual([['Lore', 'MissingBook']]);
    expect(calls.listEntriesCalls).toEqual([]);

    // Save current as a new loadout
    fireEvent.click(screen.getByRole('button', { name: 'Save current as loadout' }));
    fireEvent.click(screen.getByRole('button', { name: 'Save loadout' }));
    expect(screen.getByRole('alert').textContent).toContain('Please enter a loadout name.');

    fireEvent.change(screen.getByLabelText('Loadout name'), { target: { value: 'Dragon Run' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save loadout' }));
    await screen.findByText('Dragon Run');
    expect(calls.savedLoadoutsHistory.length).toBe(1);

    // Inline delete confirmation (no window.confirm)
    const deleteButtons = screen.getAllByRole('button', { name: 'Delete' });
    fireEvent.click(deleteButtons[0]!);
    fireEvent.click(screen.getByRole('button', { name: 'Confirm delete' }));
    await waitFor(() => expect(screen.queryByText('Campaign Setup')).toBeNull());
});

test('health check runs offline audit, filters severity, jumps to Entries, and opens in editor', async () => {
    const { options, calls } = createHarness({ initialBook: 'Lore' });
    render(<WorldInfoEngineApp options={options} />);

    // Switch to Health Check tab
    fireEvent.click(screen.getByRole('tab', { name: 'Health Check' }));
    fireEvent.click(screen.getByRole('button', { name: 'Run check' }));

    // Finds both Empty Dynamic (error) and stale L1 on Dragon in the north (info)
    await screen.findByText('No trigger keywords');
    expect(screen.getByText('L1 summary card is stale')).toBeTruthy();

    // Filter to Info only
    fireEvent.click(screen.getByRole('button', { name: 'Info (1)' }));
    expect(screen.queryByText('No trigger keywords')).toBeNull();
    expect(screen.getByText('L1 summary card is stale')).toBeTruthy();

    // Open in editor invokes host action
    fireEvent.click(screen.getByRole('button', { name: 'Open in editor' }));
    await waitFor(() => expect(calls.openedEntries).toEqual([{ world: 'Lore', uid: 7 }]));

    // Inspect entry jumps to Entries tab on UID 7
    fireEvent.click(screen.getByRole('button', { name: 'Inspect entry' }));
    await screen.findByRole('heading', { name: 'Dragon in the north' });
    expect(screen.getByRole('tab', { name: 'Entries' }).getAttribute('aria-selected')).toBe('true');

    // Switching back to Health Check preserves the scan report and active filter
    fireEvent.click(screen.getByRole('tab', { name: 'Health Check' }));
    expect(screen.getByText('L1 summary card is stale')).toBeTruthy();
    expect(screen.queryByText('No trigger keywords')).toBeNull();
});

test('entries tab renders L1 stale badge, saves L1, shows short entry invariant, and runs sync', async () => {
    const { options, calls } = createHarness({ initialBook: 'Lore' });
    render(<WorldInfoEngineApp options={options} />);

    // Default tab when initialBook is provided is Entries
    expect(screen.getByRole('tab', { name: 'Entries' }).getAttribute('aria-selected')).toBe('true');
    await screen.findByRole('heading', { name: 'Dragon in the north' });
    expect(screen.getAllByText('L1 stale').length).toBeGreaterThan(0);
    expect(screen.getByText(/Long original text/)).toBeTruthy();

    // Edit and save L1
    fireEvent.change(screen.getByLabelText('L1 summary card'), { target: { value: 'Updated dragon card' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save L1' }));
    await screen.findByText('L1 summary saved.');
    expect(calls.updatedL1).toEqual([
        { bookName: 'Lore', uid: 7, l1Card: 'Updated dragon card', source: 'manual' },
    ]);

    // Select short entry (#8, 140 tokens <= 250) and verify backend invariant notice
    fireEvent.click(screen.getByRole('button', { name: /Empty Dynamic/ }));
    await screen.findByText(/Short entries \(250 tokens or fewer\)/);

    // Sync Vectors reports result
    fireEvent.click(screen.getByRole('button', { name: 'Sync Vectors' }));
    await screen.findByText('Sync complete (3 updated).');
});

test('branch state tab renders timed world info pills, variables, injects, and no-chat empty state', async () => {
    const { options } = createHarness();
    render(<WorldInfoEngineApp options={options} />);

    fireEvent.click(screen.getByRole('tab', { name: 'Branch State' }));
    await screen.findByText('chat_123');
    await screen.findByText('Lore#7');
    expect(screen.getByText('3 turns')).toBeTruthy();
    expect(screen.getByText('2 turns')).toBeTruthy();
    expect(screen.getByText('calm')).toBeTruthy();
    expect(screen.getByText('anchor-citadel')).toBeTruthy();
    expect(screen.getByText('Keep tone atmospheric.')).toBeTruthy();
    expect(screen.getByText('Third Age')).toBeTruthy();

    cleanup();

    const empty = createHarness({ noActiveChat: true });
    render(<WorldInfoEngineApp options={empty.options} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Branch State' }));
    await screen.findByText('No active chat');
});

test('compiler tab displays status, toggles scope, triggers compile actions, and handles legacy fallback', async () => {
    const { options, calls } = createHarness();
    render(<WorldInfoEngineApp options={options} />);

    fireEvent.click(screen.getByRole('tab', { name: 'Compiler' }));
    await screen.findByText('LLM + Agent');
    expect(screen.getByText('Remote: text-embedding-3-small')).toBeTruthy();
    expect(screen.getByText('4 / 20')).toBeTruthy();
    expect(screen.getByText('world_setting')).toBeTruthy();
    expect(screen.getByText('Vectors: 10 / 12')).toBeTruthy();
    expect(calls.compilerStatusCalls[0]).toEqual(['SideQuest']);

    fireEvent.click(screen.getByRole('button', { name: 'All books' }));
    await waitFor(() => expect(calls.compilerStatusCalls.at(-1)).toBeUndefined());

    fireEvent.click(screen.getByRole('button', { name: 'Compile & Sync' }));
    await screen.findByText(/Compile finished for "SideQuest": 0 LLM, 4 local, 2 cached, 9 units, 9 vectors synced\./);
    expect(calls.compileBookCalls[0]).toEqual({ bookName: 'SideQuest', useLlm: false, forceRecompile: false, syncVectors: true });

    fireEvent.click(screen.getByRole('button', { name: 'LLM Upgrade' }));
    await screen.findByText(/3 LLM, 1 local, 2 cached, 9 units, 9 vectors synced \(1,000 LLM tokens\)/);
    expect(calls.compileBookCalls[1]).toEqual({ bookName: 'SideQuest', useLlm: true, forceRecompile: false, syncVectors: true });

    fireEvent.click(screen.getByRole('button', { name: 'Force Local Rebuild' }));
    await waitFor(() => expect(calls.compileBookCalls[2]).toEqual({ bookName: 'SideQuest', useLlm: false, forceRecompile: true, syncVectors: true }));

    cleanup();
    const legacy = createHarness({
        compilerStatus: {
            mode: 'legacy', embeddingSource: 'local', embeddingModel: null,
            remoteApiConfigured: false, offlineLlmCompileEnabled: false, autoVectorIndexEnabled: false,
            backgroundGovernance: {
                totalLlmCalls: 0, totalSucceededEntries: 0, totalFailedEntries: 0,
                totalDeferredBudgetEntries: 0, windowCallsUsed: 0, windowCallsLimit: 10,
                windowTokensUsed: 0, windowTokensLimit: 10000, activeQuarantinedEntries: 0,
            },
            books: [{
                bookName: 'SideQuest', totalEntries: 3, enabledEntries: 3,
                llmCompiledEntries: 0, localCompiledEntries: 0, uncompiledEntries: 3,
                compiledUnits: 0, vectorizedUnits: 0, bookRole: '', lastCompiledAtMs: 0,
            }],
        },
    });
    render(<WorldInfoEngineApp options={legacy.options} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Compiler' }));
    await screen.findByText('Legacy');
    expect(screen.getByText('Embedding: Not configured')).toBeTruthy();
    expect(screen.getByRole<HTMLButtonElement>('button', { name: 'LLM Upgrade' }).disabled).toBe(true);

    cleanup();
    const unavailable = createHarness({ omitCompilerApi: true });
    render(<WorldInfoEngineApp options={unavailable.options} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Compiler' }));
    await screen.findByText('World Compiler API is unavailable in this host build.');
});
