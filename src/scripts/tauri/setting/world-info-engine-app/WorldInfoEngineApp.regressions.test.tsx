import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, test } from '@rstest/core';

import { mapWithConcurrency } from './format';
import { WorldInfoEngineApp } from './WorldInfoEngineApp';
import type {
    ChatStateVersion,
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
