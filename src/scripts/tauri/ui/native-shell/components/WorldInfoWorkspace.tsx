import { useState, type FormEvent } from 'react';
import type {
    NativeShellState, NativeShellStore, NativeWorldEntry,
    NativeWorldEntryUpsertInput, NativeWorldSearchMode,
} from '../types.ts';

export type WorldInfoWorkspaceProps = { state: NativeShellState; store: NativeShellStore };

const SEARCH_MODES: readonly { id: NativeWorldSearchMode; label: string }[] = [
    { id: 'keyword', label: 'Keyword' },
    { id: 'fts', label: 'FTS5' },
    { id: 'vector', label: 'Vector' },
    { id: 'graph', label: 'Graph' },
];

const parseCsv = (raw: string): string[] => raw.split(',').map((item) => item.trim()).filter((item) => item.length > 0);
const parseIntFallback = (raw: string, fallback: number): number => {
    const parsed = Number.parseInt(raw, 10);
    return Number.isSafeInteger(parsed) ? parsed : fallback;
};

type WorldEntryEditorProps = {
    bookName: string;
    initialEntry: NativeWorldEntry | null;
    nextUid: number;
    isNew: boolean;
    onSave: (targetBook: string, entry: NativeWorldEntryUpsertInput) => Promise<void>;
    onDelete: (targetBook: string, uid: number) => Promise<void>;
};

function WorldEntryEditor({ bookName, initialEntry, nextUid, isNew, onSave, onDelete }: WorldEntryEditorProps) {
    const [uidText, setUidText] = useState(String(initialEntry?.uid ?? nextUid));
    const [comment, setComment] = useState(initialEntry?.comment ?? '');
    const [keysText, setKeysText] = useState((initialEntry?.keys ?? []).join(', '));
    const [secondaryKeysText, setSecondaryKeysText] = useState((initialEntry?.secondaryKeys ?? []).join(', '));
    const [inclusionGroup, setInclusionGroup] = useState(initialEntry?.inclusionGroup ?? '');
    const [positionText, setPositionText] = useState(String(initialEntry?.position ?? 0));
    const [depthText, setDepthText] = useState(String(initialEntry?.depth ?? 4));
    const [displayOrderText, setDisplayOrderText] = useState(String(initialEntry?.displayOrder ?? 10));
    const [constant, setConstant] = useState(initialEntry?.constant ?? false);
    const [disabled, setDisabled] = useState(initialEntry?.disabled ?? false);
    const [content, setContent] = useState(initialEntry?.content ?? '');
    const [busy, setBusy] = useState(false);

    const handleSubmit = (event: FormEvent<HTMLFormElement>) => {
        event.preventDefault();
        const targetBook = bookName;
        const resolvedUid = Math.max(0, parseIntFallback(uidText, nextUid));
        setBusy(true);
        void onSave(targetBook, {
            uid: resolvedUid,
            comment: comment.trim() || `Entry #${resolvedUid}`,
            keys: parseCsv(keysText),
            secondaryKeys: parseCsv(secondaryKeysText),
            inclusionGroup: inclusionGroup.trim(),
            position: parseIntFallback(positionText, 0),
            depth: Math.max(0, parseIntFallback(depthText, 4)),
            displayOrder: parseIntFallback(displayOrderText, 10),
            constant, disabled, content,
        }).catch(() => {}).finally(() => setBusy(false));
    };

    const handleDelete = () => {
        if (!initialEntry) return;
        const targetBook = bookName;
        const targetUid = initialEntry.uid;
        setBusy(true);
        void onDelete(targetBook, targetUid).catch(() => {}).finally(() => setBusy(false));
    };

    const l1Preview = initialEntry?.l1Card || content.trim().slice(0, 140) || 'No L1 summary card yet.';

    return (
        <form className="tt-ns-card" onSubmit={handleSubmit}>
            <div className="tt-ns-card-header">
                <h2 className="tt-ns-card-title">
                    {isNew ? `New Entry in ${bookName}` : `Entry #${initialEntry?.uid ?? nextUid} · ${initialEntry?.comment || 'Untitled'}`}
                </h2>
                <div className="tt-ns-row">
                    {initialEntry ? <span className="tt-ns-pill is-info">{initialEntry.tokenCount} tok</span> : null}
                    <button type="submit" className="tt-ns-btn is-primary is-sm" disabled={busy}>{busy ? 'Saving…' : 'Save Entry'}</button>
                    <button type="button" className="tt-ns-btn is-danger is-sm" disabled={busy || isNew || !initialEntry} onClick={handleDelete}>Delete Entry</button>
                </div>
            </div>

            <div className="tt-ns-grid-2">
                <div className="tt-ns-field">
                    <label htmlFor="tt-wi-comment" className="tt-ns-field-label">Comment / Title</label>
                    <input id="tt-wi-comment" className="tt-ns-input" value={comment} onChange={(e) => setComment(e.target.value)} placeholder="Entry title" />
                </div>
                <div className="tt-ns-field">
                    <label htmlFor="tt-wi-uid" className="tt-ns-field-label">UID</label>
                    <input id="tt-wi-uid" type="number" min={0} className="tt-ns-input" value={uidText} disabled={!isNew} onChange={(e) => setUidText(e.target.value)} />
                </div>
                <div className="tt-ns-field">
                    <label htmlFor="tt-wi-keys" className="tt-ns-field-label">Primary Keys (comma-separated)</label>
                    <input id="tt-wi-keys" className="tt-ns-input" value={keysText} onChange={(e) => setKeysText(e.target.value)} placeholder="clocktower, silver key" />
                </div>
                <div className="tt-ns-field">
                    <label htmlFor="tt-wi-secondary-keys" className="tt-ns-field-label">Secondary Keys (comma-separated)</label>
                    <input id="tt-wi-secondary-keys" className="tt-ns-input" value={secondaryKeysText} onChange={(e) => setSecondaryKeysText(e.target.value)} placeholder="optional filter keywords" />
                </div>
                <div className="tt-ns-field">
                    <label htmlFor="tt-wi-group" className="tt-ns-field-label">Inclusion Group</label>
                    <input id="tt-wi-group" className="tt-ns-input" value={inclusionGroup} onChange={(e) => setInclusionGroup(e.target.value)} placeholder="lore-core" />
                </div>
                <div className="tt-ns-row">
                    <div className="tt-ns-field">
                        <label htmlFor="tt-wi-position" className="tt-ns-field-label">Position</label>
                        <input id="tt-wi-position" type="number" className="tt-ns-input" value={positionText} onChange={(e) => setPositionText(e.target.value)} />
                    </div>
                    <div className="tt-ns-field">
                        <label htmlFor="tt-wi-depth" className="tt-ns-field-label">Depth</label>
                        <input id="tt-wi-depth" type="number" min={0} className="tt-ns-input" value={depthText} onChange={(e) => setDepthText(e.target.value)} />
                    </div>
                    <div className="tt-ns-field">
                        <label htmlFor="tt-wi-order" className="tt-ns-field-label">Order</label>
                        <input id="tt-wi-order" type="number" className="tt-ns-input" value={displayOrderText} onChange={(e) => setDisplayOrderText(e.target.value)} />
                    </div>
                </div>
            </div>

            <div className="tt-ns-row">
                <label htmlFor="tt-wi-constant" className="tt-ns-row">
                    <input id="tt-wi-constant" type="checkbox" checked={constant} onChange={(e) => setConstant(e.target.checked)} />
                    <span className="tt-ns-field-label">Constant</span>
                </label>
                <label htmlFor="tt-wi-disabled" className="tt-ns-row">
                    <input id="tt-wi-disabled" type="checkbox" checked={disabled} onChange={(e) => setDisabled(e.target.checked)} />
                    <span className="tt-ns-field-label">Disabled</span>
                </label>
            </div>

            <div className="tt-ns-field">
                <label htmlFor="tt-wi-content" className="tt-ns-field-label">Content (L2 Full Lore)</label>
                <textarea id="tt-wi-content" className="tt-ns-textarea" rows={5} value={content} onChange={(e) => setContent(e.target.value)} placeholder="Full WorldInfo entry body…" />
            </div>

            <div className="tt-ns-field">
                <div className="tt-ns-row-between">
                    <span className="tt-ns-field-label">L1 Summary Card Preview</span>
                    <span className="tt-ns-pill">{initialEntry?.l1Source ?? 'auto'}</span>
                </div>
                <pre className="tt-ns-code-block">{l1Preview}</pre>
            </div>
        </form>
    );
}

export function WorldInfoWorkspace({ state, store }: WorldInfoWorkspaceProps) {
    const [filterText, setFilterText] = useState('');
    const [selectedUid, setSelectedUid] = useState<number | 'new' | null>(null);
    const [searchQuery, setSearchQuery] = useState(state.worldSearchQuery);
    const [modes, setModes] = useState<NativeWorldSearchMode[]>(['keyword', 'fts', 'vector', 'graph']);
    const [syncBusy, setSyncBusy] = useState(false);

    const selectedBookName = state.selectedWorldBook ?? state.worldBooks[0]?.name ?? null;
    const activeBook = state.worldBooks.find((b) => b.name === selectedBookName) ?? null;

    const needle = filterText.trim().toLowerCase();
    const filteredEntries = state.worldEntries.filter((entry) => {
        if (!needle) return true;
        return `#${entry.uid} ${entry.comment} ${entry.keys.join(' ')} ${entry.secondaryKeys.join(' ')}`.toLowerCase().includes(needle);
    });

    const isCreatingNew = selectedUid === 'new';
    const activeEntry = isCreatingNew
        ? null
        : (state.worldEntries.find((entry) => entry.uid === selectedUid) ?? filteredEntries[0] ?? state.worldEntries[0] ?? null);
    const nextUid = state.worldEntries.reduce((max, entry) => Math.max(max, entry.uid), 100) + 1;

    const toggleMode = (mode: NativeWorldSearchMode) => {
        setModes((prev) => (prev.includes(mode) ? prev.filter((item) => item !== mode) : [...prev, mode]));
    };

    const runSync = (action: (book: string) => Promise<void>) => {
        const targetBook = selectedBookName;
        if (!targetBook) return;
        setSyncBusy(true);
        void action(targetBook).catch(() => {}).finally(() => setSyncBusy(false));
    };

    return (
        <div className="tt-ns-split-workspace">
            <aside className="tt-ns-split-list" aria-label="WorldInfo Lorebooks and Entries">
                <div className="tt-ns-sidebar-header">
                    <h2 className="tt-ns-sidebar-title">WorldInfo Studio</h2>
                    <button type="button" className="tt-ns-btn is-primary is-sm" disabled={!selectedBookName} onClick={() => setSelectedUid('new')}>+ New Entry</button>
                </div>

                <div className="tt-ns-split-list-body">
                    <div className="tt-ns-field">
                        <label htmlFor="tt-wi-book-select" className="tt-ns-field-label">Active Lorebook</label>
                        <select
                            id="tt-wi-book-select"
                            className="tt-ns-select"
                            value={selectedBookName ?? ''}
                            onChange={(e) => { setSelectedUid(null); void store.selectWorldBook(e.target.value).catch(() => {}); }}
                        >
                            {state.worldBooks.length === 0 ? <option value="">No worldbooks found</option> : state.worldBooks.map((book) => (
                                <option key={book.name} value={book.name}>{book.displayName} ({book.entryCount})</option>
                            ))}
                        </select>
                    </div>

                    <div className="tt-ns-field">
                        <label htmlFor="tt-wi-entry-filter" className="tt-ns-field-label">Filter Entries</label>
                        <input id="tt-wi-entry-filter" className="tt-ns-input" value={filterText} onChange={(e) => setFilterText(e.target.value)} placeholder="Filter by #uid, comment, keys…" />
                    </div>

                    <ul className="tt-ns-list">
                        {filteredEntries.map((entry) => {
                            const isActive = !isCreatingNew && activeEntry?.uid === entry.uid;
                            return (
                                <li key={`${entry.bookName}::${entry.uid}`}>
                                    <button type="button" className={`tt-ns-list-item-btn${isActive ? ' is-active' : ''}`} onClick={() => setSelectedUid(entry.uid)}>
                                        <div className="tt-ns-item-meta">
                                            <span className="tt-ns-item-title">#{entry.uid} · {entry.comment || 'Untitled'}</span>
                                            <span className="tt-ns-item-sub">{entry.keys.join(', ') || 'No trigger keys'}</span>
                                            <div className="tt-ns-row">
                                                <span className="tt-ns-pill">{entry.tokenCount} tok</span>
                                                {entry.constant ? <span className="tt-ns-pill is-info">constant</span> : null}
                                                {entry.disabled ? <span className="tt-ns-pill is-warning">disabled</span> : null}
                                            </div>
                                        </div>
                                    </button>
                                </li>
                            );
                        })}
                        {filteredEntries.length === 0 ? (
                            <li className="tt-ns-item-sub">{state.worldBookError ? 'Failed to load lorebook entries.' : 'No matching entries in this lorebook.'}</li>
                        ) : null}
                    </ul>
                </div>
            </aside>

            <section className="tt-ns-split-detail" aria-label="WorldInfo Editor and Hybrid Search">
                {state.worldBookError ? (
                    <div className="tt-ns-alert-inline is-danger" role="alert">
                        <strong>Lorebook load error{selectedBookName ? ` (${selectedBookName})` : ''}:</strong> {state.worldBookError}
                    </div>
                ) : null}

                <div className="tt-ns-card">
                    <div className="tt-ns-card-header">
                        <div className="tt-ns-row">
                            <h2 className="tt-ns-card-title">{activeBook?.displayName ?? 'Select a Lorebook'}</h2>
                            {activeBook ? (
                                <>
                                    <span className="tt-ns-pill is-accent">Rev {activeBook.revision}</span>
                                    <span className="tt-ns-pill">{activeBook.entryCount} entries</span>
                                </>
                            ) : null}
                        </div>
                        <div className="tt-ns-row">
                            <button type="button" className="tt-ns-btn is-sm" disabled={!selectedBookName || syncBusy} onClick={() => runSync((book) => store.syncWorldBookGraph(book))}>
                                Sync SQLite Graph (world_edges)
                            </button>
                            <button type="button" className="tt-ns-btn is-sm" disabled={!selectedBookName || syncBusy} onClick={() => runSync((book) => store.syncWorldBookVectors(book))}>
                                Sync Vectors (vectors-v2.redb)
                            </button>
                        </div>
                    </div>
                </div>

                {selectedBookName ? (
                    <WorldEntryEditor
                        key={`${selectedBookName}::${isCreatingNew ? 'new' : String(activeEntry?.uid ?? 'none')}::${activeBook?.revision ?? 0}`}
                        bookName={selectedBookName}
                        initialEntry={activeEntry}
                        nextUid={nextUid}
                        isNew={isCreatingNew || !activeEntry}
                        onSave={async (targetBook, entry) => {
                            const saved = await store.upsertWorldEntry(targetBook, entry);
                            setSelectedUid(saved.uid);
                        }}
                        onDelete={async (targetBook, uid) => {
                            await store.deleteWorldEntry(targetBook, uid);
                            setSelectedUid(null);
                        }}
                    />
                ) : (
                    <div className="tt-ns-card"><p className="tt-ns-item-sub">Select a lorebook to inspect and edit entries.</p></div>
                )}

                <form
                    className="tt-ns-card"
                    onSubmit={(event) => {
                        event.preventDefault();
                        void store.searchWorldInfo(searchQuery, modes.length > 0 ? modes : undefined).catch(() => {});
                    }}
                >
                    <div className="tt-ns-card-header">
                        <h2 className="tt-ns-card-title">4-Path Hybrid Search Tester</h2>
                        <button type="submit" className="tt-ns-btn is-primary is-sm">Search</button>
                    </div>

                    <div className="tt-ns-field">
                        <label htmlFor="tt-wi-hybrid-query" className="tt-ns-field-label">Retrieval Query</label>
                        <input id="tt-wi-hybrid-query" className="tt-ns-input" value={searchQuery} onChange={(e) => setSearchQuery(e.target.value)} placeholder="Test keyword, FTS5, vector, and graph recall…" />
                    </div>

                    <div className="tt-ns-row">
                        {SEARCH_MODES.map((item) => (
                            <label key={item.id} htmlFor={`tt-wi-mode-${item.id}`} className="tt-ns-row">
                                <input id={`tt-wi-mode-${item.id}`} type="checkbox" checked={modes.includes(item.id)} onChange={() => toggleMode(item.id)} />
                                <span className="tt-ns-field-label">{item.label}</span>
                            </label>
                        ))}
                    </div>

                    {state.worldSearchHits.length > 0 ? (
                        <ul className="tt-ns-list">
                            {state.worldSearchHits.map((hit) => (
                                <li key={`${hit.entryRef}-${hit.uid}`} className="tt-ns-audit-entry">
                                    <div className="tt-ns-row-between">
                                        <span className="tt-ns-kv-key">{hit.entryRef}</span>
                                        <div className="tt-ns-row">
                                            <span className="tt-ns-pill is-accent">score {hit.score.toFixed(2)}</span>
                                            {hit.sources.map((source) => <span key={source} className="tt-ns-pill is-info">{source}</span>)}
                                        </div>
                                    </div>
                                    <span className="tt-ns-item-title">{hit.comment}</span>
                                    <span className="tt-ns-item-sub">{hit.l1Card || 'No L1 snippet available.'}</span>
                                </li>
                            ))}
                        </ul>
                    ) : (
                        <p className="tt-ns-item-sub">Run a hybrid query to inspect ranked WorldInfo hits and recall paths.</p>
                    )}
                </form>
            </section>
        </div>
    );
}
