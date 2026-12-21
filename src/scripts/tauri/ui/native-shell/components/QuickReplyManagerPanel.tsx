import { useEffect, useState, type FormEvent } from 'react';
import { toErrorMessage } from '../store/storeHelpers.ts';
import type {
    NativeShellState, NativeShellStore, QuickReplyEntryItem, QuickReplySetItem,
} from '../types.ts';

export type QuickReplyManagerPanelProps = { state: NativeShellState; store: NativeShellStore };

function normalizeEntry(entry: QuickReplyEntryItem): QuickReplyEntryItem {
    return {
        id: entry.id,
        label: entry.label,
        title: entry.title ?? '',
        message: entry.message,
        showLabel: entry.showLabel ?? true,
        preventAutoExecute: Boolean(entry.preventAutoExecute),
        ...(entry.isHidden !== undefined ? { isHidden: entry.isHidden } : {}),
        ...(entry.raw ? { raw: { ...entry.raw } } : {}),
    };
}

function cloneSet(set: QuickReplySetItem): QuickReplySetItem {
    return {
        name: set.name,
        version: set.version ?? 2,
        disableSend: set.disableSend ?? false,
        placeBeforeInput: set.placeBeforeInput ?? false,
        injectInput: set.injectInput ?? false,
        color: set.color ?? '',
        onlyBorderColor: set.onlyBorderColor ?? false,
        qrList: set.qrList.map(normalizeEntry),
        ...(set.raw ? { raw: { ...set.raw } } : {}),
    };
}

const createEmptySet = (): QuickReplySetItem => ({
    name: '', version: 2, disableSend: false, placeBeforeInput: false,
    injectInput: false, color: '', onlyBorderColor: false, qrList: [],
});

function createNextEntry(entries: QuickReplyEntryItem[]): QuickReplyEntryItem {
    const nextId = entries.reduce((max, entry) => Math.max(max, entry.id), 0) + 1;
    return { id: nextId, label: '', title: '', message: '', showLabel: true, preventAutoExecute: false };
}

function reorderEntries(entries: QuickReplyEntryItem[], index: number, delta: -1 | 1): QuickReplyEntryItem[] {
    const target = index + delta;
    if (target < 0 || target >= entries.length) return entries;
    const next = entries.slice();
    const currentItem = next[index];
    const swapItem = next[target];
    if (!currentItem || !swapItem) return entries;
    next[index] = swapItem;
    next[target] = currentItem;
    return next;
}

export function QuickReplyManagerPanel({ store }: QuickReplyManagerPanelProps) {
    const [sets, setSets] = useState<QuickReplySetItem[]>([]);
    const [loaded, setLoaded] = useState(false);
    const [selectedSetName, setSelectedSetName] = useState<string | null>(null);
    const [isCreatingNew, setIsCreatingNew] = useState(false);
    const [draft, setDraft] = useState<QuickReplySetItem | null>(null);
    const [busy, setBusy] = useState(false);
    const [confirmDeleteName, setConfirmDeleteName] = useState<string | null>(null);
    const [error, setError] = useState<string | null>(null);
    const [notice, setNotice] = useState<string | null>(null);

    useEffect(() => {
        let cancelled = false;
        void store.client.listQuickReplySets().then((loadedSets) => {
            if (cancelled) return;
            setSets(loadedSets);
            const first = loadedSets[0] ?? null;
            setSelectedSetName(first ? first.name : null);
            setIsCreatingNew(false);
            setDraft(first ? cloneSet(first) : null);
            setError(null);
            setLoaded(true);
        }).catch((err: unknown) => {
            if (cancelled) return;
            setSets([]);
            setDraft(null);
            setError(toErrorMessage(err));
            setLoaded(true);
        });
        return () => { cancelled = true; };
    }, [store.client]);

    const reloadSets = async (preferredName?: string | null) => {
        const refreshed = await store.client.listQuickReplySets();
        setSets(refreshed);
        const target = (preferredName ? refreshed.find((item) => item.name === preferredName) : undefined)
            ?? refreshed[0]
            ?? null;
        setSelectedSetName(target ? target.name : null);
        setIsCreatingNew(false);
        setDraft(target ? cloneSet(target) : null);
        setConfirmDeleteName(null);
    };

    const handleSelectSet = (item: QuickReplySetItem) => {
        setSelectedSetName(item.name);
        setIsCreatingNew(false);
        setDraft(cloneSet(item));
        setConfirmDeleteName(null);
        setError(null);
        setNotice(null);
    };

    const handleNewSet = () => {
        setSelectedSetName(null);
        setIsCreatingNew(true);
        setDraft(createEmptySet());
        setConfirmDeleteName(null);
        setError(null);
        setNotice(null);
    };

    const updateDraft = (updater: (cur: QuickReplySetItem) => QuickReplySetItem) => {
        setDraft((prev) => (prev ? updater(prev) : prev));
        setNotice(null);
    };

    const handleAddEntry = () => updateDraft((cur) => ({ ...cur, qrList: [...cur.qrList, createNextEntry(cur.qrList)] }));
    const handleMoveEntry = (index: number, delta: -1 | 1) => updateDraft((cur) => ({ ...cur, qrList: reorderEntries(cur.qrList, index, delta) }));
    const handleRemoveEntry = (entryId: number) => updateDraft((cur) => ({ ...cur, qrList: cur.qrList.filter((entry) => entry.id !== entryId) }));
    const handleUpdateEntry = (entryId: number, patch: Partial<QuickReplyEntryItem>) => {
        updateDraft((cur) => ({
            ...cur,
            qrList: cur.qrList.map((entry) => (entry.id === entryId ? { ...entry, ...patch } : entry)),
        }));
    };

    const handleSaveSubmit = async (event: FormEvent<HTMLFormElement>) => {
        event.preventDefault();
        if (!draft) return;
        const trimmedName = draft.name.trim();
        if (!trimmedName) {
            setError('Quick Reply set name is required.');
            return;
        }
        const payload: QuickReplySetItem = {
            name: trimmedName,
            version: draft.version ?? 2,
            disableSend: Boolean(draft.disableSend),
            placeBeforeInput: Boolean(draft.placeBeforeInput),
            injectInput: Boolean(draft.injectInput),
            color: (draft.color ?? '').trim(),
            onlyBorderColor: Boolean(draft.onlyBorderColor),
            qrList: draft.qrList.map(normalizeEntry),
            ...(draft.raw ? { raw: { ...draft.raw } } : {}),
        };

        setBusy(true);
        setError(null);
        setNotice(null);
        try {
            await store.client.saveQuickReplySet(payload);
            if (!isCreatingNew && selectedSetName && selectedSetName !== trimmedName) {
                await store.client.deleteQuickReplySet(selectedSetName);
            }
            await reloadSets(trimmedName);
            setNotice(`Saved Quick Reply set "${trimmedName}" (${payload.qrList.length} entries).`);
        } catch (err) {
            setError(toErrorMessage(err));
        } finally {
            setBusy(false);
        }
    };

    const handleConfirmDelete = async (targetName: string) => {
        setBusy(true);
        setError(null);
        setNotice(null);
        try {
            await store.client.deleteQuickReplySet(targetName);
            await reloadSets(null);
            setNotice(`Deleted Quick Reply set "${targetName}".`);
        } catch (err) {
            setError(toErrorMessage(err));
        } finally {
            setBusy(false);
        }
    };

    return (
        <div className="tt-ns-split-workspace">
            <aside className="tt-ns-split-list" aria-label="Quick Reply Sets List">
                <div className="tt-ns-sidebar-header">
                    <div className="tt-ns-row">
                        <h2 className="tt-ns-sidebar-title">Quick Reply Sets</h2>
                        <span className="tt-ns-pill">{sets.length}</span>
                    </div>
                    <button type="button" className="tt-ns-btn is-primary is-sm" disabled={busy} onClick={handleNewSet}>+ New Set</button>
                </div>

                <div className="tt-ns-split-list-body">
                    {!loaded ? <p className="tt-ns-item-sub">Loading Quick Reply sets…</p> : null}
                    <ul className="tt-ns-list">
                        {sets.map((item) => {
                            const active = !isCreatingNew && selectedSetName === item.name;
                            return (
                                <li key={item.name}>
                                    <button type="button" className={`tt-ns-list-item-btn${active ? ' is-active' : ''}`} onClick={() => handleSelectSet(item)}>
                                        <div className="tt-ns-item-meta">
                                            <span className="tt-ns-item-title">{item.name}</span>
                                            <div className="tt-ns-row">
                                                <span className="tt-ns-pill">{item.qrList.length} entries</span>
                                                {item.disableSend ? <span className="tt-ns-pill is-info">No Send</span> : null}
                                                {item.color ? <span className="tt-ns-pill">{item.color}</span> : null}
                                            </div>
                                        </div>
                                    </button>
                                </li>
                            );
                        })}
                        {loaded && sets.length === 0 ? <li className="tt-ns-item-sub">No Quick Reply sets stored yet.</li> : null}
                    </ul>
                </div>
            </aside>

            <section className="tt-ns-split-detail" aria-label="Quick Reply Set Editor">
                {error ? <div className="tt-ns-alert-inline is-danger" role="alert">{error}</div> : null}
                {notice ? <div className="tt-ns-alert-inline" aria-live="polite">{notice}</div> : null}

                {draft ? (
                    <form className="tt-ns-list" style={{ gap: '16px' }} onSubmit={(event) => { void handleSaveSubmit(event); }}>
                        <div className="tt-ns-card">
                            <div className="tt-ns-card-header">
                                <div className="tt-ns-row">
                                    <h2 className="tt-ns-card-title">
                                        {isCreatingNew ? 'New Quick Reply Set' : `Quick Reply Set: ${selectedSetName ?? draft.name}`}
                                    </h2>
                                    <span className="tt-ns-pill">{draft.qrList.length} entries</span>
                                </div>
                                <div className="tt-ns-row">
                                    <button type="submit" className="tt-ns-btn is-primary is-sm" disabled={busy}>
                                        {busy ? 'Saving…' : 'Save Quick Reply Set'}
                                    </button>
                                    {!isCreatingNew && selectedSetName ? (
                                        confirmDeleteName === selectedSetName ? (
                                            <>
                                                <button type="button" className="tt-ns-btn is-danger is-sm" disabled={busy} onClick={() => { void handleConfirmDelete(selectedSetName); }}>
                                                    Confirm Delete
                                                </button>
                                                <button type="button" className="tt-ns-btn is-sm" disabled={busy} onClick={() => setConfirmDeleteName(null)}>Cancel</button>
                                            </>
                                        ) : (
                                            <button type="button" className="tt-ns-btn is-danger is-sm" disabled={busy} onClick={() => setConfirmDeleteName(selectedSetName)}>
                                                Delete Set
                                            </button>
                                        )
                                    ) : null}
                                </div>
                            </div>

                            <div className="tt-ns-grid-2">
                                <div className="tt-ns-field">
                                    <label htmlFor="tt-qr-set-name" className="tt-ns-field-label">Set Name *</label>
                                    <input id="tt-qr-set-name" className="tt-ns-input" placeholder="e.g. CombatQR" value={draft.name} disabled={busy} onChange={(e) => updateDraft((cur) => ({ ...cur, name: e.target.value }))} required />
                                </div>
                                <div className="tt-ns-field">
                                    <label htmlFor="tt-qr-set-color" className="tt-ns-field-label">Color</label>
                                    <input id="tt-qr-set-color" className="tt-ns-input" placeholder="e.g. #4f46e5" value={draft.color ?? ''} disabled={busy} onChange={(e) => updateDraft((cur) => ({ ...cur, color: e.target.value }))} />
                                </div>
                            </div>

                            <div className="tt-ns-row">
                                <label htmlFor="tt-qr-disable-send" className="tt-ns-row">
                                    <input id="tt-qr-disable-send" type="checkbox" checked={Boolean(draft.disableSend)} disabled={busy} onChange={(e) => updateDraft((cur) => ({ ...cur, disableSend: e.target.checked }))} />
                                    <span className="tt-ns-field-label">Disable Send</span>
                                </label>
                                <label htmlFor="tt-qr-place-before" className="tt-ns-row">
                                    <input id="tt-qr-place-before" type="checkbox" checked={Boolean(draft.placeBeforeInput)} disabled={busy} onChange={(e) => updateDraft((cur) => ({ ...cur, placeBeforeInput: e.target.checked }))} />
                                    <span className="tt-ns-field-label">Place Before Input</span>
                                </label>
                                <label htmlFor="tt-qr-inject-input" className="tt-ns-row">
                                    <input id="tt-qr-inject-input" type="checkbox" checked={Boolean(draft.injectInput)} disabled={busy} onChange={(e) => updateDraft((cur) => ({ ...cur, injectInput: e.target.checked }))} />
                                    <span className="tt-ns-field-label">Inject Input</span>
                                </label>
                            </div>
                        </div>

                        <div className="tt-ns-card">
                            <div className="tt-ns-card-header">
                                <h2 className="tt-ns-card-title">Quick Reply Entries (getqr)</h2>
                                <button type="button" className="tt-ns-btn is-primary is-sm" disabled={busy} onClick={handleAddEntry}>+ Add Entry</button>
                            </div>

                            {draft.qrList.length > 0 ? (
                                <ul className="tt-ns-list" style={{ gap: '10px' }}>
                                    {draft.qrList.map((entry, idx) => (
                                        <li key={entry.id} className="tt-ns-audit-entry" style={{ gap: '8px', padding: '10px' }}>
                                            <div className="tt-ns-row-between">
                                                <div className="tt-ns-row">
                                                    <span className="tt-ns-kv-key">#{entry.id}</span>
                                                    <span className="tt-ns-item-title">{entry.label.trim() || `Entry ${idx + 1}`}</span>
                                                </div>
                                                <div className="tt-ns-row">
                                                    <button type="button" className="tt-ns-btn is-sm" aria-label={`Move entry ${idx + 1} up`} disabled={busy || idx === 0} onClick={() => handleMoveEntry(idx, -1)}>Up</button>
                                                    <button type="button" className="tt-ns-btn is-sm" aria-label={`Move entry ${idx + 1} down`} disabled={busy || idx === draft.qrList.length - 1} onClick={() => handleMoveEntry(idx, 1)}>Down</button>
                                                    <button type="button" className="tt-ns-btn is-danger is-sm" aria-label={`Delete entry ${idx + 1}`} disabled={busy} onClick={() => handleRemoveEntry(entry.id)}>Delete</button>
                                                </div>
                                            </div>

                                            <div className="tt-ns-grid-2">
                                                <div className="tt-ns-field">
                                                    <label htmlFor={`tt-qr-label-${entry.id}`} className="tt-ns-field-label">Label</label>
                                                    <input id={`tt-qr-label-${entry.id}`} className="tt-ns-input" placeholder="Button label" value={entry.label} disabled={busy} onChange={(e) => handleUpdateEntry(entry.id, { label: e.target.value })} />
                                                </div>
                                                <div className="tt-ns-field">
                                                    <label htmlFor={`tt-qr-title-${entry.id}`} className="tt-ns-field-label">Title / Tooltip</label>
                                                    <input id={`tt-qr-title-${entry.id}`} className="tt-ns-input" placeholder="Optional hover tooltip" value={entry.title ?? ''} disabled={busy} onChange={(e) => handleUpdateEntry(entry.id, { title: e.target.value })} />
                                                </div>
                                            </div>

                                            <div className="tt-ns-field">
                                                <label htmlFor={`tt-qr-msg-${entry.id}`} className="tt-ns-field-label">Message / Slash Command</label>
                                                <textarea id={`tt-qr-msg-${entry.id}`} className="tt-ns-textarea is-mono" rows={2} placeholder="/echo Hello or prompt snippet…" value={entry.message} disabled={busy} onChange={(e) => handleUpdateEntry(entry.id, { message: e.target.value })} />
                                            </div>

                                            <div className="tt-ns-row">
                                                <label htmlFor={`tt-qr-show-label-${entry.id}`} className="tt-ns-row">
                                                    <input id={`tt-qr-show-label-${entry.id}`} type="checkbox" checked={entry.showLabel ?? true} disabled={busy} onChange={(e) => handleUpdateEntry(entry.id, { showLabel: e.target.checked })} />
                                                    <span className="tt-ns-field-label">Show Label</span>
                                                </label>
                                                <label htmlFor={`tt-qr-no-auto-${entry.id}`} className="tt-ns-row">
                                                    <input id={`tt-qr-no-auto-${entry.id}`} type="checkbox" checked={Boolean(entry.preventAutoExecute)} disabled={busy} onChange={(e) => handleUpdateEntry(entry.id, { preventAutoExecute: e.target.checked })} />
                                                    <span className="tt-ns-field-label">Prevent Auto-Execute</span>
                                                </label>
                                            </div>
                                        </li>
                                    ))}
                                </ul>
                            ) : (
                                <p className="tt-ns-item-sub">No entries in this set yet. Click &ldquo;+ Add Entry&rdquo; to add a Quick Reply button or slash command.</p>
                            )}
                        </div>
                    </form>
                ) : (
                    <div className="tt-ns-card">
                        <p className="tt-ns-item-sub">Select a Quick Reply set from the left panel or click &ldquo;+ New Set&rdquo; to create one.</p>
                    </div>
                )}
            </section>
        </div>
    );
}
