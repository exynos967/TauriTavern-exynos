import { useEffect, useMemo, useRef, useState } from 'react';

import {
    bookSetsMatch,
    clipText,
    createLoadoutId,
    fill,
    formatTokenCount,
    mapWithConcurrency,
} from './format';
import { LoadoutEditorCard, type LoadoutEditorState } from './LoadoutEditorCard';
import type {
    Translate,
    WorldInfoBook,
    WorldInfoEngineActions,
    WorldInfoEngineClient,
    WorldInfoGlobalLoadout,
    WorldInfoLoadoutsPort,
} from './WorldInfoEngineContract';

export type LoadoutsTabProps = {
    books: readonly WorldInfoBook[];
    booksLoaded: boolean;
    activeBooks: readonly string[];
    engine: WorldInfoEngineClient;
    loadouts: WorldInfoLoadoutsPort;
    actions: WorldInfoEngineActions;
    tr: Translate;
    onActiveBooksChange: (next: string[]) => void;
    onOpenBook: (book: string) => void;
};

type TokenStats = {
    key: string;
    constantTokens: number;
    failedCount: number;
};

export function LoadoutsTab({
    books,
    booksLoaded,
    activeBooks,
    engine,
    loadouts,
    actions,
    tr,
    onActiveBooksChange,
    onOpenBook,
}: LoadoutsTabProps) {
    const [savedLoadouts, setSavedLoadouts] = useState<WorldInfoGlobalLoadout[]>(
        () => loadouts.listLoadouts(),
    );
    const [busy, setBusy] = useState(false);
    const [status, setStatus] = useState('');
    const [error, setError] = useState('');
    const [confirmClear, setConfirmClear] = useState(false);
    const [confirmDeleteId, setConfirmDeleteId] = useState<string | null>(null);
    const [editor, setEditor] = useState<LoadoutEditorState | null>(null);
    const [tokenStats, setTokenStats] = useState<TokenStats | null>(null);
    const tokenEpochRef = useRef(0);

    const activeKey = activeBooks.join('\u0000');

    useEffect(() => {
        if (activeBooks.length === 0) return;
        const epoch = ++tokenEpochRef.current;
        const targetKey = activeKey;
        const booksSnapshot = [...activeBooks];

        void mapWithConcurrency(booksSnapshot, 4, name => engine.listEntries(name)).then((results) => {
            if (epoch !== tokenEpochRef.current) return;
            let sum = 0;
            let failedCount = 0;
            for (const outcome of results) {
                if (outcome.status !== 'fulfilled') {
                    failedCount += 1;
                    continue;
                }
                for (const entry of outcome.value) {
                    if (!entry.disabled && entry.constant && Number.isFinite(entry.tokenCount)) {
                        sum += Math.max(0, entry.tokenCount);
                    }
                }
            }
            setTokenStats({ key: targetKey, constantTokens: sum, failedCount });
        });
        return () => {
            tokenEpochRef.current += 1;
        };
    }, [activeBooks, activeKey, engine]);

    const knownBooksMap = useMemo(() => {
        const map = new Map<string, WorldInfoBook>();
        for (const book of books) map.set(book.name, book);
        return map;
    }, [books]);

    const currentTokenStats = activeBooks.length > 0 && tokenStats?.key === activeKey ? tokenStats : null;

    const constantTokenLabel = activeBooks.length === 0
        ? fill(tr('{tokens} constant tokens'), { tokens: 0 })
        : currentTokenStats
            ? fill(tr('{tokens} constant tokens'), { tokens: formatTokenCount(currentTokenStats.constantTokens) })
            : tr('Calculating constant tokens…');

    const applyBooks = async (
        nextBooks: string[],
        successMessage: (applied: string[], missing: string[]) => string,
    ) => {
        setBusy(true);
        setError('');
        try {
            const result = await loadouts.applyActiveBooks(nextBooks);
            onActiveBooksChange(result.applied);
            setConfirmClear(false);
            setStatus(successMessage(result.applied, result.missing));
        } catch (reason) {
            setError(actions.errorText(reason) || tr('Failed to update active global worldbooks.'));
        } finally {
            setBusy(false);
        }
    };

    const persistLoadouts = async (nextList: WorldInfoGlobalLoadout[], message: string) => {
        setBusy(true);
        setError('');
        try {
            const saved = await loadouts.saveLoadouts(nextList);
            setSavedLoadouts(saved);
            setStatus(message);
            return true;
        } catch (reason) {
            setError(actions.errorText(reason) || tr('Failed to save loadouts.'));
            return false;
        } finally {
            setBusy(false);
        }
    };

    const openCreateEditor = (seedBooks: readonly string[]) => {
        setError('');
        setConfirmDeleteId(null);
        setConfirmClear(false);
        setEditor({
            mode: 'create',
            id: null,
            name: '',
            selectedBooks: new Set(seedBooks),
            search: '',
            validationError: '',
        });
    };

    const openEditEditor = (loadout: WorldInfoGlobalLoadout) => {
        setError('');
        setConfirmDeleteId(null);
        setConfirmClear(false);
        setEditor({
            mode: 'edit',
            id: loadout.id,
            name: loadout.name,
            selectedBooks: new Set(loadout.books),
            search: '',
            validationError: '',
        });
    };

    const saveEditor = async () => {
        if (!editor) return;
        const trimmedName = editor.name.trim();
        if (!trimmedName) {
            setEditor(prev => (prev ? { ...prev, validationError: tr('Please enter a loadout name.') } : null));
            return;
        }
        if (editor.mode === 'edit' && (!editor.id || !savedLoadouts.some(item => item.id === editor.id))) {
            setError(tr('This loadout was deleted and could not be updated.'));
            setEditor(null);
            return;
        }
        const orderedBooks: string[] = [];
        for (const book of books) {
            if (editor.selectedBooks.has(book.name)) orderedBooks.push(book.name);
        }
        for (const extra of editor.selectedBooks) {
            if (!orderedBooks.includes(extra)) orderedBooks.push(extra);
        }
        const now = Date.now();
        const nextList: WorldInfoGlobalLoadout[] = editor.mode === 'edit' && editor.id
            ? savedLoadouts.map(item => (
                item.id === editor.id
                    ? { id: item.id, name: trimmedName, books: orderedBooks, updatedAtMs: now }
                    : item
            ))
            : [...savedLoadouts, { id: createLoadoutId(), name: trimmedName, books: orderedBooks, updatedAtMs: now }];

        const ok = await persistLoadouts(nextList, fill(tr('Saved loadout "{name}".'), { name: trimmedName }));
        if (ok) setEditor(null);
    };

    const handleOverwrite = async (loadout: WorldInfoGlobalLoadout) => {
        const nextList = savedLoadouts.map(item => (
            item.id === loadout.id
                ? { ...item, books: [...activeBooks], updatedAtMs: Date.now() }
                : item
        ));
        await persistLoadouts(
            nextList,
            fill(tr('Updated "{name}" with active global worldbooks.'), { name: loadout.name }),
        );
    };

    const handleDelete = async (loadout: WorldInfoGlobalLoadout) => {
        const nextList = savedLoadouts.filter(item => item.id !== loadout.id);
        const ok = await persistLoadouts(
            nextList,
            fill(tr('Deleted loadout "{name}".'), { name: loadout.name }),
        );
        if (ok) {
            setConfirmDeleteId(null);
            setEditor(prev => (prev?.mode === 'edit' && prev.id === loadout.id ? null : prev));
        }
    };

    return (
        <section className="tt-wie-section" aria-label={tr('Loadouts')}>
            {status && (
                <output className="tt-wie-banner tt-wie-banner-status" aria-live="polite">
                    {status}
                </output>
            )}
            {error && (
                <output className="tt-wie-banner tt-wie-banner-error" role="alert">
                    {error}
                </output>
            )}

            <div className="tt-wie-card">
                <div className="tt-wie-card-header">
                    <div className="tt-wie-card-title-group">
                        <h3 className="tt-wie-card-title">{tr('Active Global Worldbooks')}</h3>
                        <span className="tt-wie-pill">{activeBooks.length}</span>
                        <span className="tt-wie-pill tt-wie-pill-muted">{constantTokenLabel}</span>
                    </div>
                    <div className="tt-wie-actions">
                        <button
                            type="button"
                            className="menu_button menu_button_icon tt-wie-btn tt-wie-btn-primary"
                            disabled={busy}
                            onClick={() => openCreateEditor(activeBooks)}
                        >
                            <i className="fa-solid fa-bookmark" aria-hidden="true" />
                            <span>{tr('Save current as loadout')}</span>
                        </button>
                        {confirmClear ? (
                            <div className="tt-wie-confirm-group">
                                <button
                                    type="button"
                                    className="menu_button tt-wie-btn tt-wie-btn-danger"
                                    disabled={busy}
                                    onClick={() => void applyBooks([], () => tr('Cleared all active global worldbooks.'))}
                                >
                                    {tr('Confirm clear')}
                                </button>
                                <button
                                    type="button"
                                    className="menu_button tt-wie-btn"
                                    disabled={busy}
                                    onClick={() => setConfirmClear(false)}
                                >
                                    {tr('Cancel')}
                                </button>
                            </div>
                        ) : (
                            <button
                                type="button"
                                className="menu_button tt-wie-btn"
                                disabled={busy || activeBooks.length === 0}
                                onClick={() => setConfirmClear(true)}
                            >
                                {tr('Clear all')}
                            </button>
                        )}
                    </div>
                </div>

                {activeBooks.length === 0 ? (
                    <p className="tt-wie-muted-text">{tr('No global worldbooks are currently active.')}</p>
                ) : (
                    <div className="tt-wie-chip-row">
                        {activeBooks.map((bookName) => {
                            const isMissing = booksLoaded && !knownBooksMap.has(bookName);
                            return (
                                <span
                                    key={bookName}
                                    className={`tt-wie-chip${isMissing ? ' is-missing' : ''}`}
                                >
                                    <button
                                        type="button"
                                        className="tt-wie-chip-open"
                                        title={fill(tr('Inspect {book} in Entries'), { book: bookName })}
                                        onClick={() => onOpenBook(bookName)}
                                    >
                                        {clipText(bookName, 48)}
                                    </button>
                                    <button
                                        type="button"
                                        className="tt-wie-chip-remove"
                                        disabled={busy}
                                        aria-label={fill(tr('Deactivate {book}'), { book: bookName })}
                                        title={fill(tr('Deactivate {book}'), { book: bookName })}
                                        onClick={() => void applyBooks(
                                            activeBooks.filter(item => item !== bookName),
                                            () => fill(tr('Deactivated "{book}".'), { book: bookName }),
                                        )}
                                    >
                                        <i className="fa-solid fa-xmark" aria-hidden="true" />
                                    </button>
                                </span>
                            );
                        })}
                    </div>
                )}

                {currentTokenStats && currentTokenStats.failedCount > 0 && (
                    <output className="tt-wie-banner tt-wie-banner-warning" aria-live="polite">
                        {fill(
                            tr('Could not load {count} active book(s) for token estimate.'),
                            { count: currentTokenStats.failedCount },
                        )}
                    </output>
                )}
            </div>

            {editor && (
                <LoadoutEditorCard
                    editor={editor}
                    books={books}
                    booksLoaded={booksLoaded}
                    busy={busy}
                    tr={tr}
                    onChange={updater => setEditor(prev => (prev ? updater(prev) : null))}
                    onSave={() => void saveEditor()}
                    onCancel={() => setEditor(null)}
                />
            )}

            <div className="tt-wie-section-header">
                <div className="tt-wie-card-title-group">
                    <h3 className="tt-wie-card-title">{tr('Saved Loadouts')}</h3>
                    <span className="tt-wie-pill">{savedLoadouts.length}</span>
                </div>
                {!editor && (
                    <button
                        type="button"
                        className="menu_button menu_button_icon tt-wie-btn"
                        disabled={busy}
                        onClick={() => openCreateEditor([])}
                    >
                        <i className="fa-solid fa-plus" aria-hidden="true" />
                        <span>{tr('New loadout')}</span>
                    </button>
                )}
            </div>

            {savedLoadouts.length === 0 ? (
                <div className="tt-wie-empty-card">
                    <i className="fa-solid fa-layer-group" aria-hidden="true" />
                    <p>{tr('No saved loadouts yet. Save your active global worldbooks to switch setups in one click.')}</p>
                </div>
            ) : (
                <div className="tt-wie-loadout-grid">
                    {savedLoadouts.map((loadout) => {
                        const isActive = bookSetsMatch(loadout.books, activeBooks);
                        const confirmingDelete = confirmDeleteId === loadout.id;
                        return (
                            <article
                                key={loadout.id}
                                className={`tt-wie-card tt-wie-loadout-card${isActive ? ' is-active' : ''}`}
                            >
                                <div className="tt-wie-card-header">
                                    <div className="tt-wie-card-title-group">
                                        <h4 className="tt-wie-loadout-name">{clipText(loadout.name, 64)}</h4>
                                        {isActive && (
                                            <span className="tt-wie-pill tt-wie-pill-accent">{tr('Active')}</span>
                                        )}
                                    </div>
                                    <span className="tt-wie-muted-text">
                                        {fill(tr('{count} books'), { count: loadout.books.length })}
                                    </span>
                                </div>

                                <div className="tt-wie-pill-row">
                                    {loadout.books.length === 0 ? (
                                        <span className="tt-wie-muted-text">{tr('Empty loadout (no global books)')}</span>
                                    ) : (
                                        loadout.books.map((bookName) => {
                                            const isMissing = booksLoaded && !knownBooksMap.has(bookName);
                                            return (
                                                <span
                                                    key={bookName}
                                                    className={`tt-wie-pill${isMissing ? ' tt-wie-pill-warning' : ''}`}
                                                    title={isMissing ? tr('Worldbook no longer exists') : bookName}
                                                >
                                                    {isMissing && (
                                                        <i className="fa-solid fa-triangle-exclamation" aria-hidden="true" />
                                                    )}
                                                    <span>{clipText(bookName, 40)}</span>
                                                </span>
                                            );
                                        })
                                    )}
                                </div>

                                <div className="tt-wie-actions tt-wie-loadout-actions">
                                    <button
                                        type="button"
                                        className="menu_button menu_button_icon tt-wie-btn tt-wie-btn-primary"
                                        disabled={busy}
                                        onClick={() => void applyBooks(
                                            loadout.books,
                                            (applied, missing) => (
                                                missing.length > 0
                                                    ? fill(
                                                        tr('Applied "{name}" ({applied} active, skipped missing: {missing}).'),
                                                        {
                                                            name: loadout.name,
                                                            applied: applied.length,
                                                            missing: missing.join(', '),
                                                        },
                                                    )
                                                    : fill(
                                                        tr('Applied "{name}" ({applied} active).'),
                                                        { name: loadout.name, applied: applied.length },
                                                    )
                                            ),
                                        )}
                                    >
                                        <i className="fa-solid fa-check" aria-hidden="true" />
                                        <span>{tr('Apply')}</span>
                                    </button>
                                    <button
                                        type="button"
                                        className="menu_button tt-wie-btn"
                                        disabled={busy}
                                        onClick={() => void handleOverwrite(loadout)}
                                    >
                                        {tr('Overwrite with active')}
                                    </button>
                                    <button
                                        type="button"
                                        className="menu_button tt-wie-btn"
                                        disabled={busy}
                                        onClick={() => openEditEditor(loadout)}
                                    >
                                        {tr('Edit')}
                                    </button>
                                    {confirmingDelete ? (
                                        <div className="tt-wie-confirm-group">
                                            <button
                                                type="button"
                                                className="menu_button tt-wie-btn tt-wie-btn-danger"
                                                disabled={busy}
                                                onClick={() => void handleDelete(loadout)}
                                            >
                                                {tr('Confirm delete')}
                                            </button>
                                            <button
                                                type="button"
                                                className="menu_button tt-wie-btn"
                                                disabled={busy}
                                                onClick={() => setConfirmDeleteId(null)}
                                            >
                                                {tr('Cancel')}
                                            </button>
                                        </div>
                                    ) : (
                                        <button
                                            type="button"
                                            className="menu_button tt-wie-btn tt-wie-btn-danger"
                                            disabled={busy}
                                            onClick={() => setConfirmDeleteId(loadout.id)}
                                        >
                                            {tr('Delete')}
                                        </button>
                                    )}
                                </div>
                            </article>
                        );
                    })}
                </div>
            )}
        </section>
    );
}
