import { useEffect, useMemo, useRef, useState } from 'react';

import { EntryDetailPane } from './EntryDetailPane';
import { clipText, entryDisplayTitle, fill, formatCompactTokens } from './format';
import {
    isEntryL1Stale,
    type Translate,
    type WorldInfoBook,
    type WorldInfoEngineActions,
    type WorldInfoEngineClient,
    type WorldInfoEntry,
    type WorldInfoSearchHit,
} from './WorldInfoEngineContract';
import { WorldInfoSearchResults } from './WorldInfoSearchResults';

export type EntriesTarget = {
    book: string;
    uid: number | null;
    nonce: number;
};

export type WorldInfoTabProps = {
    books: readonly WorldInfoBook[];
    target: EntriesTarget;
    engine: WorldInfoEngineClient;
    actions: WorldInfoEngineActions;
    tr: Translate;
};

type EntryFilter = 'all' | 'constant' | 'dynamic' | 'stale' | 'disabled';

type LoadedEntries = {
    book: string;
    entries: WorldInfoEntry[];
    error: string;
};

type SearchState = {
    book: string;
    hits: WorldInfoSearchHit[];
    diagnostics: string[];
};

type BookJob = {
    book: string;
    epoch: number;
};

const EMBEDDING_MODELS = [
    'Qwen/Qwen3-Embedding-0.6B',
    'microsoft/harrier-oss-v1-270m',
    'hotchpotch/bekko-embedding-v1-a8m',
] as const;

export function WorldInfoTab({
    books,
    target,
    engine,
    actions,
    tr,
}: WorldInfoTabProps) {
    const [pickedBook, setPickedBook] = useState(target.book);
    const [loaded, setLoaded] = useState<LoadedEntries | null>(null);
    const [selectedEntry, setSelectedEntry] = useState<WorldInfoEntry | null>(null);
    const [filter, setFilter] = useState<EntryFilter>('all');
    const [query, setQuery] = useState('');
    const [searchState, setSearchState] = useState<SearchState | null>(null);
    const [searchJob, setSearchJob] = useState<BookJob | null>(null);
    const [model, setModel] = useState<string>(EMBEDDING_MODELS[0]);
    const [syncJob, setSyncJob] = useState<BookJob | null>(null);
    const [status, setStatus] = useState('');
    const [reloadTick, setReloadTick] = useState(0);

    const pendingUidRef = useRef<number | null>(target.uid);
    const loadEpochRef = useRef(0);
    const searchEpochRef = useRef(0);
    const hitEpochRef = useRef(0);
    const syncEpochRef = useRef(0);

    const effectiveBook = useMemo(() => {
        if (pickedBook && (books.length === 0 || books.some(item => item.name === pickedBook))) {
            return pickedBook;
        }
        return books[0]?.name ?? pickedBook;
    }, [books, pickedBook]);

    useEffect(() => {
        searchEpochRef.current += 1;
        hitEpochRef.current += 1;
        syncEpochRef.current += 1;
        return () => {
            searchEpochRef.current += 1;
            hitEpochRef.current += 1;
            syncEpochRef.current += 1;
        };
    }, [effectiveBook]);

    useEffect(() => {
        if (!effectiveBook) return;
        const epoch = ++loadEpochRef.current;
        const targetBook = effectiveBook;

        void engine.listEntries(targetBook).then(
            (rows) => {
                if (epoch !== loadEpochRef.current) return;
                setLoaded({ book: targetBook, entries: rows, error: '' });
                const requestedUid = pendingUidRef.current;
                pendingUidRef.current = null;
                setSelectedEntry((current) => {
                    if (requestedUid !== null) {
                        const matched = rows.find(row => row.uid === requestedUid);
                        if (matched) return matched;
                    }
                    if (current && current.bookName === targetBook) {
                        const preserved = rows.find(row => row.uid === current.uid);
                        if (preserved) return preserved;
                    }
                    return rows[0] ?? null;
                });
            },
            (reason: unknown) => {
                if (epoch !== loadEpochRef.current) return;
                setLoaded({
                    book: targetBook,
                    entries: [],
                    error: actions.errorText(reason) || tr('Failed to load entries.'),
                });
                setSelectedEntry(null);
            },
        );
        return () => {
            loadEpochRef.current += 1;
        };
    }, [actions, effectiveBook, engine, reloadTick, tr]);

    const entries = useMemo(() => (
        effectiveBook && loaded?.book === effectiveBook ? loaded.entries : []
    ), [effectiveBook, loaded]);

    const loadingEntries = Boolean(effectiveBook) && loaded?.book !== effectiveBook;
    const loadError = effectiveBook && loaded?.book === effectiveBook ? loaded.error : '';
    const hasSearched = searchState?.book === effectiveBook;
    const searchHits = hasSearched ? searchState.hits : [];
    const searchDiagnostics = hasSearched ? searchState.diagnostics : [];
    const searching = searchJob !== null && searchJob.book === effectiveBook;
    const syncing = syncJob !== null && syncJob.book === effectiveBook;

    const counts = useMemo(() => {
        let constant = 0;
        let dynamic = 0;
        let stale = 0;
        let disabled = 0;
        for (const entry of entries) {
            if (entry.disabled) { disabled += 1; continue; }
            if (entry.constant) constant += 1;
            else dynamic += 1;
            if (isEntryL1Stale(entry)) stale += 1;
        }
        return { all: entries.length, constant, dynamic, stale, disabled };
    }, [entries]);

    const visibleEntries = useMemo(() => {
        switch (filter) {
            case 'constant': return entries.filter(entry => !entry.disabled && entry.constant);
            case 'dynamic': return entries.filter(entry => !entry.disabled && !entry.constant);
            case 'stale': return entries.filter(entry => !entry.disabled && isEntryL1Stale(entry));
            case 'disabled': return entries.filter(entry => entry.disabled);
            default: return entries;
        }
    }, [entries, filter]);

    const activeEntry = useMemo(() => {
        if (
            selectedEntry
            && selectedEntry.bookName === effectiveBook
            && visibleEntries.some(entry => entry.uid === selectedEntry.uid)
        ) {
            return selectedEntry;
        }
        return visibleEntries[0] ?? null;
    }, [effectiveBook, selectedEntry, visibleEntries]);

    const runSync = async (kind: 'vectors' | 'graph') => {
        if (!effectiveBook || syncing) return;
        const epoch = ++syncEpochRef.current;
        const targetBook = effectiveBook;
        setSyncJob({ book: targetBook, epoch });
        setStatus(kind === 'vectors' ? tr('Syncing vectors…') : tr('Syncing graph…'));
        try {
            const count = kind === 'vectors'
                ? await engine.syncBookVectors({ bookName: targetBook, model })
                : await engine.syncBookGraph(targetBook);
            if (epoch !== syncEpochRef.current) return;
            setStatus(fill(tr('Sync complete ({count} updated).'), { count }));
            setReloadTick(tick => tick + 1);
        } catch (reason) {
            if (epoch !== syncEpochRef.current) return;
            setStatus(fill(tr('Sync failed: {error}'), { error: actions.errorText(reason) }));
        } finally {
            setSyncJob(curr => (curr?.epoch === epoch ? null : curr));
        }
    };

    const runSearch = async () => {
        const trimmed = query.trim();
        if (!trimmed || searching) return;
        const epoch = ++searchEpochRef.current;
        const targetBook = effectiveBook;
        setSearchJob({ book: targetBook, epoch });
        setStatus(tr('Searching…'));
        try {
            const result = await engine.search({
                query: trimmed,
                ...(targetBook ? { books: [targetBook] } : {}),
                topK: 20,
                model,
            });
            if (epoch !== searchEpochRef.current) return;
            const hits = Array.isArray(result.hits) ? result.hits : [];
            setSearchState({
                book: targetBook,
                hits,
                diagnostics: Array.isArray(result.diagnostics) ? result.diagnostics : [],
            });
            setStatus(fill(tr('Search complete ({count} hits).'), { count: hits.length }));
        } catch (reason) {
            if (epoch !== searchEpochRef.current) return;
            setStatus(fill(tr('Search failed: {error}'), { error: actions.errorText(reason) }));
        } finally {
            setSearchJob(curr => (curr?.epoch === epoch ? null : curr));
        }
    };

    const clearSearch = () => {
        searchEpochRef.current += 1;
        setSearchJob(null);
        setQuery('');
        setSearchState(null);
        setStatus('');
    };

    const openSearchHit = async (hit: WorldInfoSearchHit) => {
        const epoch = ++hitEpochRef.current;
        try {
            const fetched = await engine.getEntry(hit.book, hit.uid);
            if (epoch !== hitEpochRef.current || !fetched) return;
            if (fetched.bookName && effectiveBook && fetched.bookName !== effectiveBook) return;
            setFilter('all');
            setSelectedEntry(fetched);
        } catch (reason) {
            if (epoch !== hitEpochRef.current) return;
            actions.reportError(reason);
        }
    };

    const handleEntrySaved = (updated: WorldInfoEntry, targetBook: string) => {
        const savedBook = updated.bookName || targetBook;
        const normalized = updated.bookName ? updated : { ...updated, bookName: savedBook };
        setLoaded(prev => (
            prev && prev.book === savedBook
                ? { ...prev, entries: prev.entries.map(item => (item.uid === normalized.uid ? normalized : item)) }
                : prev
        ));
        if (effectiveBook !== savedBook) return;
        setStatus(tr('L1 summary saved.'));
        setSelectedEntry(current => (
            current && current.bookName === savedBook && current.uid === normalized.uid ? normalized : current
        ));
        setReloadTick(tick => tick + 1);
    };

    const entryModeBadge = (entry: WorldInfoEntry): { label: string; className: string } => {
        if (entry.disabled) return { label: tr('Disabled'), className: 'tt-wie-pill-muted' };
        if (entry.position === 7) return { label: tr('Outlet'), className: 'tt-wie-pill-info' };
        if (entry.constant) return { label: tr('Constant'), className: 'tt-wie-pill-accent' };
        return { label: tr('Dynamic'), className: '' };
    };

    const filterButtons: readonly { id: EntryFilter; label: string; extraClass?: string }[] = [
        { id: 'all', label: fill(tr('All ({count})'), { count: counts.all }) },
        { id: 'constant', label: fill(tr('Constant ({count})'), { count: counts.constant }) },
        { id: 'dynamic', label: fill(tr('Dynamic ({count})'), { count: counts.dynamic }) },
        { id: 'stale', label: fill(tr('L1 stale ({count})'), { count: counts.stale }), extraClass: 'tt-wie-filter-info' },
        { id: 'disabled', label: fill(tr('Disabled ({count})'), { count: counts.disabled }) },
    ];

    return (
        <section className="tt-wie-section" aria-label={tr('Entries')}>
            <div className="tt-wie-card tt-wie-toolbar-card">
                <div className="tt-wie-bar">
                    <label className="tt-wie-inline-field">
                        <span className="tt-wie-field-label">{tr('Worldbook')}</span>
                        <select
                            className="text_pole tt-wie-select"
                            aria-label={tr('Worldbook')}
                            value={effectiveBook}
                            disabled={books.length === 0}
                            onChange={(event) => {
                                pendingUidRef.current = null;
                                searchEpochRef.current += 1;
                                hitEpochRef.current += 1;
                                syncEpochRef.current += 1;
                                setSearchState(null);
                                setSearchJob(null);
                                setSyncJob(null);
                                setStatus('');
                                setPickedBook(event.target.value);
                            }}
                        >
                            {books.length === 0 ? (
                                <option value="">{tr('Select book')}</option>
                            ) : (
                                books.map(item => (
                                    <option key={item.name} value={item.name}>
                                        {item.displayName || item.name}
                                    </option>
                                ))
                            )}
                        </select>
                    </label>

                    <div className="tt-wie-search-bar">
                        <input
                            type="search"
                            className="text_pole tt-wie-input tt-wie-search-input"
                            aria-label={tr('Search entries')}
                            placeholder={tr('Search entries…')}
                            value={query}
                            onChange={event => setQuery(event.target.value)}
                            onKeyDown={(event) => {
                                if (event.key === 'Enter' && query.trim() && !searching) {
                                    void runSearch();
                                }
                            }}
                        />
                        <button
                            type="button"
                            className="menu_button menu_button_icon tt-wie-btn tt-wie-btn-primary"
                            disabled={searching || !query.trim()}
                            onClick={() => void runSearch()}
                        >
                            <i className="fa-solid fa-magnifying-glass" aria-hidden="true" />
                            <span>{tr('Search')}</span>
                        </button>
                        {(hasSearched || query) && (
                            <button type="button" className="menu_button tt-wie-btn" onClick={clearSearch}>
                                {tr('Clear')}
                            </button>
                        )}
                    </div>
                </div>

                <div className="tt-wie-filter-row" role="group" aria-label={tr('Filter entries')}>
                    {filterButtons.map(item => (
                        <button
                            key={item.id}
                            type="button"
                            className={`tt-wie-filter-pill${item.extraClass ? ` ${item.extraClass}` : ''}`}
                            aria-pressed={filter === item.id}
                            onClick={() => setFilter(item.id)}
                        >
                            {item.label}
                        </button>
                    ))}
                </div>

                <div className="tt-wie-bar tt-wie-index-bar">
                    <label className="tt-wie-inline-field">
                        <span className="tt-wie-field-label">{tr('Embedding model')}</span>
                        <select
                            className="text_pole tt-wie-select tt-wie-model-select"
                            aria-label={tr('Embedding model')}
                            value={model}
                            onChange={event => setModel(event.target.value)}
                        >
                            {EMBEDDING_MODELS.map(value => (
                                <option key={value} value={value}>{value}</option>
                            ))}
                        </select>
                    </label>
                    <div className="tt-wie-actions">
                        <button
                            type="button"
                            className="menu_button menu_button_icon tt-wie-btn"
                            disabled={!effectiveBook || syncing}
                            onClick={() => void runSync('vectors')}
                        >
                            <i className="fa-solid fa-diagram-project" aria-hidden="true" />
                            <span>{tr('Sync Vectors')}</span>
                        </button>
                        <button
                            type="button"
                            className="menu_button menu_button_icon tt-wie-btn"
                            disabled={!effectiveBook || syncing}
                            onClick={() => void runSync('graph')}
                        >
                            <i className="fa-solid fa-share-nodes" aria-hidden="true" />
                            <span>{tr('Sync Graph')}</span>
                        </button>
                    </div>
                    {status && (
                        <output className="tt-wie-inline-status" aria-live="polite">
                            {status}
                        </output>
                    )}
                </div>
            </div>

            {hasSearched && (
                <WorldInfoSearchResults
                    hits={searchHits}
                    diagnostics={searchDiagnostics}
                    tr={tr}
                    onSelectHit={hit => void openSearchHit(hit)}
                />
            )}

            {loadError && (
                <output className="tt-wie-banner tt-wie-banner-error" role="alert">
                    {loadError}
                </output>
            )}

            <div className="tt-wie-split">
                <div className="tt-wie-list-pane">
                    {loadingEntries ? (
                        <p className="tt-wie-muted-text tt-wie-pane-placeholder">{tr('Loading entries…')}</p>
                    ) : visibleEntries.length === 0 ? (
                        <p className="tt-wie-muted-text tt-wie-pane-placeholder">
                            {entries.length === 0
                                ? tr('No entries in this worldbook.')
                                : tr('No entries match this filter.')}
                        </p>
                    ) : (
                        <ul className="tt-wie-list" aria-label={tr('Entries')}>
                            {visibleEntries.map((entry) => {
                                const badge = entryModeBadge(entry);
                                const stale = !entry.disabled && isEntryL1Stale(entry);
                                const keysPreview = entry.keys.length > 0
                                    ? clipText(entry.keys.join(', '), 88)
                                    : '';
                                return (
                                    <li key={entry.uid} className="tt-wie-entry-item">
                                        <button
                                            type="button"
                                            className="tt-wie-list-btn"
                                            aria-pressed={activeEntry?.uid === entry.uid}
                                            onClick={() => setSelectedEntry(entry)}
                                        >
                                            <div className="tt-wie-entry-row-top">
                                                <span className="tt-wie-entry-title">
                                                    {clipText(entryDisplayTitle(entry), 72)}
                                                </span>
                                                <span className="tt-wie-entry-uid">#{entry.uid}</span>
                                            </div>
                                            <div className="tt-wie-pill-row">
                                                <span className="tt-wie-pill">
                                                    {fill(tr('{tokens} tok'), { tokens: formatCompactTokens(entry.tokenCount) })}
                                                </span>
                                                <span className={`tt-wie-pill ${badge.className}`}>
                                                    {badge.label}
                                                </span>
                                                {stale && (
                                                    <span className="tt-wie-pill tt-wie-pill-info">
                                                        {tr('L1 stale')}
                                                    </span>
                                                )}
                                            </div>
                                            {keysPreview && (
                                                <span className="tt-wie-entry-keys">{keysPreview}</span>
                                            )}
                                        </button>
                                    </li>
                                );
                            })}
                        </ul>
                    )}
                </div>

                <EntryDetailPane
                    key={activeEntry ? `${activeEntry.bookName || effectiveBook}#${activeEntry.uid}` : 'empty'}
                    entry={activeEntry}
                    book={effectiveBook}
                    engine={engine}
                    actions={actions}
                    tr={tr}
                    onSaved={handleEntrySaved}
                />
            </div>
        </section>
    );
}
