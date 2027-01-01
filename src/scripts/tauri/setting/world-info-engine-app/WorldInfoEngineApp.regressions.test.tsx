import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, test } from '@rstest/core';

import { mapWithConcurrency } from './format';
import { WorldInfoEngineApp } from './WorldInfoEngineApp';
import type {
    ChatStateVersion,
    WorldCompilerCompileResult,
    WorldCompilerStatus,
    WorldInfoBook,
    WorldInfoEngineOptions,
    WorldInfoEntry,
    WorldInfoGlobalLoadout,
} from './WorldInfoEngineContract';

afterEach(cleanup);

function makeEntry(overrides: Partial<WorldInfoEntry> = {}): WorldInfoEntry {
    return {
        id: 1,
        bookName: 'Lore',
        entryKey: 'Lore#1',
        uid: 1,
        displayOrder: 100,
        comment: 'Alpha Entry',
        content: 'Lore content.',
        contentSha256: 'sha-1',
        tokenCount: 300,
        l0Line: 'Alpha Entry',
        l1Card: 'Alpha summary',
        l1Source: 'auto',
        l1ContentSha256: 'sha-1',
        disabled: false,
        constant: false,
        vectorized: false,
        selective: false,
        selectiveLogic: 'AndAny',
        keys: ['alpha', 'alpha'],
        keysText: 'alpha, alpha',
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

function makeStateVersion(id: string, createdAtMs: number, mood: string): ChatStateVersion {
    return {
        workspaceKey: 'chat_1',
        stateId: id,
        parentStateId: null,
        runId: null,
        contentDigest: `digest-${id}`,
        createdAtMs,
        variables: { mood },
        sceneWorkingSet: {
            timedWorldInfo: { sticky: {}, cooldown: {} },
            activeAnchors: [],
            persistentInjects: [],
        },
        persistManifestJson: null,
    };
}

function makeOptions(overrides: {
    initialBook?: string;
    books?: WorldInfoBook[];
    listBooksImpl?: () => Promise<WorldInfoBook[]>;
    listEntriesImpl?: (bookName: string) => Promise<WorldInfoEntry[]>;
    updateEntryL1Impl?: WorldInfoEngineOptions['engine']['updateEntryL1'];
    activeBooks?: string[];
    loadouts?: WorldInfoGlobalLoadout[];
    states?: ChatStateVersion[];
    getStateImpl?: (workspaceKey: string, stateId: string) => Promise<ChatStateVersion | null>;
} = {}): WorldInfoEngineOptions {
    const books = overrides.books ?? [makeBook('Lore', 1), makeBook('Side', 1)];
    let savedLoadouts = [...(overrides.loadouts ?? [])];
    const activeBooks = [...(overrides.activeBooks ?? [])];
    const states = overrides.states ?? [];

    return {
        ...(overrides.initialBook !== undefined ? { initialBook: overrides.initialBook } : {}),
        tr: (key: string) => key,
        engine: {
            listBooks: overrides.listBooksImpl ?? (() => Promise.resolve(books)),
            listEntries: overrides.listEntriesImpl ?? (() => Promise.resolve([])),
            getEntry: () => Promise.resolve(null),
            updateEntryL1: overrides.updateEntryL1Impl ?? (payload => Promise.resolve(
                makeEntry({ bookName: payload.bookName, uid: payload.uid, l1Card: payload.l1Card }),
            )),
            syncBookVectors: () => Promise.resolve(0),
            syncBookGraph: () => Promise.resolve(0),
            listCatalog: () => Promise.resolve({ total: 0, offset: 0, limit: 20, items: [] }),
            search: opts => Promise.resolve({ query: opts.query, hits: [] }),
            readEntries: () => Promise.resolve([]),
        },
        state: {
            listStates: () => Promise.resolve(states),
            getState: overrides.getStateImpl ?? ((_, stateId) => Promise.resolve(
                states.find(item => item.stateId === stateId) ?? null,
            )),
            commitState: () => Promise.resolve(makeStateVersion('commit', 1, 'ok')),
            pruneUnreachableStates: () => Promise.resolve(0),
            getGlobalVariables: () => Promise.resolve({}),
            setGlobalVariables: () => Promise.resolve(),
            resolveCurrentWorkspaceKey: () => Promise.resolve('chat_1'),
        },
        loadouts: {
            getActiveBooks: () => [...activeBooks],
            listLoadouts: () => savedLoadouts.map(item => ({ ...item, books: [...item.books] })),
            saveLoadouts: (next) => {
                savedLoadouts = next.map(item => ({ ...item, books: [...item.books] }));
                return Promise.resolve(savedLoadouts);
            },
            applyActiveBooks: requested => Promise.resolve({ applied: requested, missing: [] }),
        },
        actions: {
            openEntry: () => Promise.resolve({ opened: true }),
            copyText: () => Promise.resolve(),
            reportError: () => {},
            errorText: err => (err instanceof Error ? err.message : String(err)),
        },
    };
}

test('mapWithConcurrency caps in-flight work and preserves settled order', async () => {
    let active = 0;
    let peak = 0;
    const outcomes = await mapWithConcurrency([1, 2, 3, 4, 5, 6], 2, async (item) => {
        active += 1;
        peak = Math.max(peak, active);
        await Promise.resolve();
        active -= 1;
        if (item === 3) throw new Error('boom');
        return item * 10;
    });
    expect(peak).toBeLessThanOrEqual(2);
    expect(outcomes.map(o => (o.status === 'fulfilled' ? o.value : 'err'))).toEqual([10, 20, 'err', 40, 50, 60]);
});

test('loadouts derives constant tokens without listEntries, surfaces missing active books, handles listBooks failure, and closes active editor on delete', async () => {
    const listEntriesCalls: string[] = [];
    const options = makeOptions({
        books: [makeBook('GoodBook', 1, 150)],
        activeBooks: ['GoodBook', 'BrokenBook'],
        loadouts: [{ id: 'l1', name: 'Edited Loadout', books: ['GoneBook'], updatedAtMs: 1 }],
        listEntriesImpl: (bookName) => {
            listEntriesCalls.push(bookName);
            return Promise.reject(new Error('LoadoutsTab must not call listEntries'));
        },
    });
    render(<WorldInfoEngineApp options={options} />);

    await screen.findByText(/150 constant tokens/);
    await screen.findByText('Could not load 1 active book(s) for token estimate.');
    expect(listEntriesCalls).toEqual([]);

    // Deleting the actively edited loadout closes the edit card cleanly
    fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    expect(screen.getByText('Missing')).toBeTruthy();
    fireEvent.click(screen.getByRole('button', { name: 'Delete' }));
    fireEvent.click(screen.getByRole('button', { name: 'Confirm delete' }));
    await waitFor(() => expect(screen.queryByRole('heading', { name: 'Edit loadout' })).toBeNull());

    // Empty library still marks missing loadout books once booksLoaded is true
    cleanup();
    render(
        <WorldInfoEngineApp
            options={makeOptions({
                books: [],
                activeBooks: [],
                loadouts: [{ id: 'l2', name: 'EmptyLib Loadout', books: ['GoneBook'], updatedAtMs: 2 }],
            })}
        />,
    );
    await screen.findByText('EmptyLib Loadout');
    fireEvent.click(screen.getByRole('button', { name: 'Edit' }));
    await screen.findByText('Missing');

    // listBooks failure surfaces error banner and hides the calculating token spinner
    cleanup();
    render(
        <WorldInfoEngineApp
            options={makeOptions({
                activeBooks: ['GoodBook'],
                listBooksImpl: () => Promise.reject(new Error('SQLite busy')),
            })}
        />,
    );
    await screen.findByText('SQLite busy');
    expect(screen.queryByText('Calculating constant tokens…')).toBeNull();
});

test('health check audits succeeded books and surfaces skipped failed books banner', async () => {
    const options = makeOptions({
        activeBooks: ['Lore', 'Broken'],
        listEntriesImpl: (bookName) => (
            bookName === 'Broken'
                ? Promise.reject(new Error('missing book'))
                : Promise.resolve([makeEntry({ bookName: 'Lore', uid: 2, keys: [] })])
        ),
    });
    render(<WorldInfoEngineApp options={options} />);

    fireEvent.click(screen.getByRole('tab', { name: 'Health Check' }));
    fireEvent.click(screen.getByRole('button', { name: 'Run check' }));

    await screen.findByText('No trigger keywords');
    expect(screen.getByText('Skipped 1 book(s) that could not be loaded: Broken')).toBeTruthy();
});

test('entries tab blocks cross-book late L1 save contamination and updates activeEntry when filter hides selection', async () => {
    let resolveLateSave!: (entry: WorldInfoEntry) => void;
    const loreEntry = makeEntry({ bookName: 'Lore', uid: 1, comment: 'Lore Entry', constant: false, keys: ['dup', 'dup'] });
    const loreConstant = makeEntry({ bookName: 'Lore', uid: 2, comment: 'Lore Constant', constant: true, keys: [] });
    const sideEntry = makeEntry({ bookName: 'Side', uid: 1, comment: 'Side Entry', constant: true, l1Card: 'Side summary' });

    const options = makeOptions({
        initialBook: 'Lore',
        listEntriesImpl: book => Promise.resolve(book === 'Lore' ? [loreEntry, loreConstant] : [sideEntry]),
        updateEntryL1Impl: () => new Promise<WorldInfoEntry>((resolve) => { resolveLateSave = resolve; }),
    });
    render(<WorldInfoEngineApp options={options} />);

    await screen.findByRole('heading', { name: 'Lore Entry' });

    // Filtering to Constant while dynamic Lore Entry is selected switches activeEntry to Lore Constant
    fireEvent.click(screen.getByRole('button', { name: 'Constant (1)' }));
    await screen.findByRole('heading', { name: 'Lore Constant' });

    // Start saving on Lore, then switch book to Side before save resolves
    fireEvent.change(screen.getByLabelText('L1 summary card'), { target: { value: 'Stale lore edit' } });
    fireEvent.click(screen.getByRole('button', { name: 'Save L1' }));
    fireEvent.change(screen.getByLabelText('Worldbook'), { target: { value: 'Side' } });
    await screen.findByRole('heading', { name: 'Side Entry' });

    resolveLateSave({ ...loreConstant, l1Card: 'Stale lore edit' });
    await waitFor(() => expect(screen.getByRole('heading', { name: 'Side Entry' })).toBeTruthy());
    expect(screen.getByLabelText<HTMLTextAreaElement>('L1 summary card').value).toBe('Side summary');
});

test('branch state handles null snapshot cleanly and ignores stale initial getState after selecting another version', async () => {
    const vNew = makeStateVersion('state-new', 2000, 'initial-mood');
    const vOld = makeStateVersion('state-old', 1000, 'selected-mood');
    const vGone = makeStateVersion('state-gone', 500, 'gone-mood');

    let resolveInitialGet!: (value: ChatStateVersion | null) => void;
    const options = makeOptions({
        states: [vNew, vOld, vGone],
        getStateImpl: (_, stateId) => {
            if (stateId === 'state-new') {
                return new Promise<ChatStateVersion | null>((resolve) => { resolveInitialGet = resolve; });
            }
            if (stateId === 'state-gone') {
                return Promise.resolve(null);
            }
            return Promise.resolve(vOld);
        },
    });
    render(<WorldInfoEngineApp options={options} />);

    fireEvent.click(screen.getByRole('tab', { name: 'Branch State' }));
    await screen.findByText('chat_1');

    // Click vOld BEFORE initial getState(vNew) resolves
    fireEvent.click(screen.getByRole('button', { name: /state-old/ }));
    await screen.findByText('selected-mood');

    // Now resolve slow initial getState(vNew); it must NOT overwrite vOld
    resolveInitialGet(vNew);
    await waitFor(() => expect(screen.getByText('selected-mood')).toBeTruthy());
    expect(screen.queryByText('initial-mood')).toBeNull();

    // Clicking a pruned snapshot (getState returns null) shows a clear alert without silently clearing selection
    fireEvent.click(screen.getByRole('button', { name: /state-gone/ }));
    await screen.findByText('This state snapshot is no longer available.');
    expect(screen.getByText('selected-mood')).toBeTruthy();
});

test('compiler tab ignores stale scope status responses arriving out of order', async () => {
    let resolveActive!: (value: WorldCompilerStatus) => void;
    const baseGov = {
        totalLlmCalls: 0, totalSucceededEntries: 0, totalFailedEntries: 0,
        totalDeferredBudgetEntries: 0, windowCallsUsed: 0, windowCallsLimit: 10,
        windowTokensUsed: 0, windowTokensLimit: 10000, activeQuarantinedEntries: 0,
    };
    const allStatus: WorldCompilerStatus = {
        mode: 'compiler_local', embeddingSource: 'local', embeddingModel: 'bge-small',
        remoteApiConfigured: false, offlineLlmCompileEnabled: false, autoVectorIndexEnabled: true,
        backgroundGovernance: baseGov,
        books: [{
            bookName: 'AllBook', totalEntries: 5, enabledEntries: 5,
            llmCompiledEntries: 0, localCompiledEntries: 5, uncompiledEntries: 0,
            compiledUnits: 5, vectorizedUnits: 5, bookRole: '', lastCompiledAtMs: 0,
        }],
    };
    const staleActiveStatus: WorldCompilerStatus = {
        ...allStatus,
        books: [{
            bookName: 'StaleActiveBook', totalEntries: 1, enabledEntries: 1,
            llmCompiledEntries: 0, localCompiledEntries: 0, uncompiledEntries: 1,
            compiledUnits: 0, vectorizedUnits: 0, bookRole: '', lastCompiledAtMs: 0,
        }],
    };

    const options = makeOptions({ activeBooks: ['Lore'] });
    options.engine.getCompilerStatus = (requestedBooks) => (
        requestedBooks
            ? new Promise<WorldCompilerStatus>((resolve) => { resolveActive = resolve; })
            : Promise.resolve(allStatus)
    );

    render(<WorldInfoEngineApp options={options} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Compiler' }));

    // Switch to All books before Active books status resolves
    fireEvent.click(screen.getByRole('button', { name: 'All books' }));
    await screen.findByText('AllBook');

    // Resolving the stale Active books promise must not overwrite AllBook
    resolveActive(staleActiveStatus);
    await waitFor(() => expect(screen.getByText('AllBook')).toBeTruthy());
    expect(screen.queryByText('StaleActiveBook')).toBeNull();
});

test('compiler tab preserves in-flight LLM Upgrade across tab switches and avoids duplicate IPC calls', async () => {
    let resolveCompile!: (value: WorldCompilerCompileResult) => void;
    let compileCalls = 0;
    const status: WorldCompilerStatus = {
        mode: 'compiler_llm', embeddingSource: 'remote', embeddingModel: 'text-embedding-3-small',
        remoteApiConfigured: true, llmRouteSource: 'secondary_api', llmRouteLabel: 'OpenAI / gpt-4o-mini',
        offlineLlmCompileEnabled: true, autoVectorIndexEnabled: true,
        backgroundGovernance: {
            totalLlmCalls: 1, totalSucceededEntries: 1, totalFailedEntries: 0,
            totalDeferredBudgetEntries: 0, windowCallsUsed: 1, windowCallsLimit: 10,
            windowTokensUsed: 500, windowTokensLimit: 10000, activeQuarantinedEntries: 0,
        },
        books: [{
            bookName: 'Lore', totalEntries: 4, enabledEntries: 4,
            llmCompiledEntries: 1, localCompiledEntries: 2, uncompiledEntries: 1,
            compiledUnits: 8, vectorEligibleUnits: 6, vectorizedUnits: 5,
            bookRole: 'world_setting', lastCompiledAtMs: 0,
        }],
    };
    const options = makeOptions({ activeBooks: ['Lore'] });
    options.engine.getCompilerStatus = () => Promise.resolve(status);
    options.engine.compileBook = () => {
        compileCalls += 1;
        return new Promise<WorldCompilerCompileResult>((resolve) => { resolveCompile = resolve; });
    };

    render(<WorldInfoEngineApp options={options} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Compiler' }));
    await screen.findByText('LLM route: OpenAI / gpt-4o-mini');
    expect(screen.getByText('Vectors: 5 / 6')).toBeTruthy();

    fireEvent.click(screen.getByRole('button', { name: 'LLM Upgrade' }));
    expect(compileCalls).toBe(1);
    expect(screen.getByText('Upgrading "Lore" with LLM…')).toBeTruthy();

    // Switch away to Entries and back to Compiler while compile IPC is still pending
    fireEvent.click(screen.getByRole('tab', { name: 'Entries' }));
    fireEvent.click(screen.getByRole('tab', { name: 'Compiler' }));

    await screen.findByText('Upgrading "Lore" with LLM…');
    await screen.findByRole('button', { name: 'Upgrading…' });
    expect(screen.getByRole<HTMLButtonElement>('button', { name: 'Compile & Sync' }).disabled).toBe(true);
    expect(screen.getByRole<HTMLButtonElement>('button', { name: 'Upgrading…' }).disabled).toBe(true);
    expect(screen.getByRole<HTMLButtonElement>('button', { name: 'Force Local Rebuild' }).disabled).toBe(true);
    expect(compileCalls).toBe(1);

    resolveCompile({
        bookName: 'Lore', entriesCompiledLlm: 2, entriesCompiledLocal: 1, entriesSkippedCached: 1,
        unitsProduced: 6, unitVectorsSynced: 6, llmPromptTokens: 400, llmCompletionTokens: 100, diagnostics: [],
    });

    await screen.findByText(/Compile finished for "Lore": 2 LLM, 1 local, 1 cached, 6 units, 6 vectors synced \(500 LLM tokens\)\./);
    expect(screen.getByRole<HTMLButtonElement>('button', { name: 'LLM Upgrade' }).disabled).toBe(false);
});

test('compiler tab gates LLM Upgrade by llmRouteSource, warns on chat_fallback, isolates scope errors, and explains Force Local Rebuild', async () => {
    const baseGov = {
        totalLlmCalls: 0, totalSucceededEntries: 0, totalFailedEntries: 0,
        totalDeferredBudgetEntries: 0, windowCallsUsed: 0, windowCallsLimit: 10,
        windowTokensUsed: 0, windowTokensLimit: 10000, activeQuarantinedEntries: 0,
    };
    const fallbackStatus: WorldCompilerStatus = {
        mode: 'legacy', embeddingSource: 'local', embeddingModel: 'bge-small',
        remoteApiConfigured: false, llmRouteSource: 'chat_fallback', llmRouteLabel: 'Main Chat (gpt-4o)',
        offlineLlmCompileEnabled: false, autoVectorIndexEnabled: false,
        backgroundGovernance: baseGov,
        books: [{
            bookName: 'Lore', totalEntries: 3, enabledEntries: 3,
            llmCompiledEntries: 2, localCompiledEntries: 1, uncompiledEntries: 0,
            compiledUnits: 10, vectorEligibleUnits: 4, vectorizedUnits: 3, bookRole: '', lastCompiledAtMs: 0,
        }],
    };
    const stubCompileBook = () => Promise.resolve({
        bookName: 'Lore', entriesCompiledLlm: 0, entriesCompiledLocal: 1, entriesSkippedCached: 0,
        unitsProduced: 1, unitVectorsSynced: 1, llmPromptTokens: 0, llmCompletionTokens: 0, diagnostics: [],
    });
    let failAllScope = false;
    const options = makeOptions({ activeBooks: ['Lore'] });
    options.engine.compileBook = stubCompileBook;
    options.engine.getCompilerStatus = (requestedBooks) => (
        !requestedBooks && failAllScope
            ? Promise.reject(new Error('DB locked'))
            : Promise.resolve(fallbackStatus)
    );

    render(<WorldInfoEngineApp options={options} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Compiler' }));

    await screen.findByText('LLM route: Main Chat (gpt-4o)');
    expect(screen.getByText(/Manual LLM Upgrade will use the main chat connection/)).toBeTruthy();
    expect(screen.getByText('Vectors: 3 / 4')).toBeTruthy();
    expect(screen.getByText(/Force Local Rebuild rebuilds local IR and clears existing LLM semantic summaries/)).toBeTruthy();
    expect(screen.getByRole<HTMLButtonElement>('button', { name: 'LLM Upgrade' }).disabled).toBe(false);

    // Failed load on scope switch must not leave stale books clickable
    failAllScope = true;
    fireEvent.click(screen.getByRole('button', { name: 'All books' }));
    await screen.findByText('DB locked');
    expect(screen.queryByRole('button', { name: 'Compile & Sync' })).toBeNull();

    // invalid_secondary_api disables LLM Upgrade while keeping local Compile & Sync enabled
    cleanup();
    const invalidOptions = makeOptions({ activeBooks: ['Lore'] });
    invalidOptions.engine.compileBook = stubCompileBook;
    invalidOptions.engine.getCompilerStatus = () => Promise.resolve({
        ...fallbackStatus,
        mode: 'compiler_llm',
        remoteApiConfigured: true,
        llmRouteSource: 'invalid_secondary_api',
        llmRouteLabel: null,
    });
    render(<WorldInfoEngineApp options={invalidOptions} />);
    fireEvent.click(screen.getByRole('tab', { name: 'Compiler' }));
    await screen.findByText('Invalid secondary API');
    expect(screen.getByRole<HTMLButtonElement>('button', { name: 'Compile & Sync' }).disabled).toBe(false);
    expect(screen.getByRole<HTMLButtonElement>('button', { name: 'LLM Upgrade' }).disabled).toBe(true);
});
