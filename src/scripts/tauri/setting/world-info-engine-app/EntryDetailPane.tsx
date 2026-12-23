import { useEffect, useRef, useState } from 'react';

import {
    countLines,
    entryDisplayTitle,
    fill,
    formatEntryPosition,
    formatTokenCount,
} from './format';
import {
    isEntryL1Stale,
    SHORT_ENTRY_L1_TOKEN_THRESHOLD,
    type Translate,
    type WorldInfoEngineActions,
    type WorldInfoEngineClient,
    type WorldInfoEntry,
} from './WorldInfoEngineContract';

export type EntryDetailPaneProps = {
    entry: WorldInfoEntry | null;
    book: string;
    engine: WorldInfoEngineClient;
    actions: WorldInfoEngineActions;
    tr: Translate;
    onSaved: (updated: WorldInfoEntry, targetBook: string) => void;
};

type L1EditState = {
    identity: string;
    draft: string;
    error: string;
    saving: boolean;
};

export function EntryDetailPane({
    entry,
    book,
    engine,
    actions,
    tr,
    onSaved,
}: EntryDetailPaneProps) {
    const targetBook = entry ? (entry.bookName || book) : book;
    const entryIdentity = entry ? `${targetBook}#${entry.uid}` : '';

    const [editState, setEditState] = useState<L1EditState>(() => ({
        identity: entryIdentity,
        draft: entry?.l1Card ?? '',
        error: '',
        saving: false,
    }));

    const mountedRef = useRef(true);
    const activeIdentityRef = useRef(entryIdentity);

    useEffect(() => {
        mountedRef.current = true;
        activeIdentityRef.current = entryIdentity;
        return () => {
            mountedRef.current = false;
        };
    }, [entryIdentity]);

    if (!entry) {
        return (
            <article className="tt-wie-card tt-wie-detail tt-wie-empty-card">
                <i className="fa-solid fa-file-lines" aria-hidden="true" />
                <p>{tr('Select an entry to inspect it.')}</p>
            </article>
        );
    }

    const draft = editState.identity === entryIdentity ? editState.draft : entry.l1Card;
    const error = editState.identity === entryIdentity ? editState.error : '';
    const saving = editState.identity === entryIdentity ? editState.saving : false;

    const title = entryDisplayTitle(entry);
    const lineCount = countLines(entry.content);
    const stale = isEntryL1Stale(entry);
    const isShort = entry.tokenCount <= SHORT_ENTRY_L1_TOKEN_THRESHOLD;
    const isDirty = draft !== entry.l1Card;
    const primaryKeys = entry.keys.map(item => item.trim()).filter(Boolean);
    const secondaryKeys = entry.secondaryKeys.map(item => item.trim()).filter(Boolean);

    const openInEditor = async () => {
        try {
            await actions.openEntry({ world: targetBook, uid: entry.uid });
        } catch (reason) {
            actions.reportError(reason);
        }
    };

    const saveL1 = async () => {
        const saveIdentity = entryIdentity;
        const saveBook = targetBook;
        const saveUid = entry.uid;
        const saveDraft = draft;
        setEditState({ identity: saveIdentity, draft: saveDraft, error: '', saving: true });
        try {
            const updated = await engine.updateEntryL1({
                bookName: saveBook,
                uid: saveUid,
                l1Card: saveDraft,
                source: 'manual',
            });
            if (!mountedRef.current || activeIdentityRef.current !== saveIdentity) {
                return;
            }
            setEditState({ identity: saveIdentity, draft: updated.l1Card, error: '', saving: false });
            onSaved(updated, saveBook);
        } catch (reason) {
            if (!mountedRef.current || activeIdentityRef.current !== saveIdentity) {
                return;
            }
            const message = actions.errorText(reason) || tr('Failed to save L1 summary.');
            setEditState(prev => (
                prev.identity === saveIdentity
                    ? { ...prev, error: message, saving: false }
                    : { identity: saveIdentity, draft: saveDraft, error: message, saving: false }
            ));
        }
    };

    return (
        <article className="tt-wie-card tt-wie-detail">
            <div className="tt-wie-detail-header">
                <div className="tt-wie-detail-title-wrap">
                    <h3 className="tt-wie-detail-title">{title}</h3>
                    <span className="tt-wie-muted-text">
                        {targetBook} · #{entry.uid}
                    </span>
                </div>
                <button
                    type="button"
                    className="menu_button menu_button_icon tt-wie-btn"
                    onClick={() => void openInEditor()}
                >
                    <i className="fa-solid fa-pen-to-square" aria-hidden="true" />
                    <span>{tr('Open in editor')}</span>
                </button>
            </div>

            <div className="tt-wie-pill-row">
                <span className="tt-wie-pill">
                    {fill(tr('{tokens} tok'), { tokens: formatTokenCount(entry.tokenCount) })}
                </span>
                <span className="tt-wie-pill">
                    {fill(tr('{lines} lines'), { lines: lineCount })}
                </span>
                <span className="tt-wie-pill">{formatEntryPosition(entry, tr)}</span>
                <span className="tt-wie-pill">
                    {fill(tr('Order {order}'), { order: entry.displayOrder })}
                </span>
                <span className="tt-wie-pill">
                    {fill(tr('L1: {source}'), { source: entry.l1Source })}
                </span>
                {entry.disabled && (
                    <span className="tt-wie-pill tt-wie-pill-muted">{tr('Disabled')}</span>
                )}
                {!entry.disabled && entry.constant && (
                    <span className="tt-wie-pill tt-wie-pill-accent">{tr('Constant')}</span>
                )}
                {entry.ignoreBudget && (
                    <span className="tt-wie-pill tt-wie-pill-warning">{tr('Ignore budget')}</span>
                )}
                {entry.inclusionGroup.trim() && (
                    <span className="tt-wie-pill">
                        {fill(tr('Group: {group}'), { group: entry.inclusionGroup.trim() })}
                    </span>
                )}
                {stale && (
                    <span className="tt-wie-pill tt-wie-pill-info">{tr('L1 stale')}</span>
                )}
            </div>

            {(primaryKeys.length > 0 || (entry.selective && secondaryKeys.length > 0)) && (
                <div className="tt-wie-keys-block">
                    {primaryKeys.length > 0 && (
                        <div className="tt-wie-pill-row">
                            <span className="tt-wie-field-label">{tr('Keys')}</span>
                            {primaryKeys.map((key, index) => (
                                <span key={`${index}:${key}`} className="tt-wie-key-chip">{key}</span>
                            ))}
                        </div>
                    )}
                    {entry.selective && secondaryKeys.length > 0 && (
                        <div className="tt-wie-pill-row">
                            <span className="tt-wie-field-label">{tr('Secondary keys')}</span>
                            {secondaryKeys.map((key, index) => (
                                <span key={`${index}:${key}`} className="tt-wie-key-chip tt-wie-key-chip-secondary">{key}</span>
                            ))}
                        </div>
                    )}
                </div>
            )}

            <div className="tt-wie-l1-section">
                <div className="tt-wie-card-header">
                    <label htmlFor="tt-wie-l1-input" className="tt-wie-field-label">
                        {tr('L1 summary card')}
                    </label>
                    {isDirty && (
                        <span className="tt-wie-pill tt-wie-pill-warning">{tr('Unsaved changes')}</span>
                    )}
                </div>

                <textarea
                    id="tt-wie-l1-input"
                    className="text_pole tt-wie-textarea"
                    rows={6}
                    value={draft}
                    onChange={event => setEditState({
                        identity: entryIdentity,
                        draft: event.target.value,
                        error,
                        saving,
                    })}
                />

                {isShort && (
                    <p className="tt-wie-muted-text">
                        {tr('Short entries (250 tokens or fewer) always retain their original L2 text as L1 on the backend.')}
                    </p>
                )}

                {error && (
                    <output className="tt-wie-banner tt-wie-banner-error" role="alert">
                        {error}
                    </output>
                )}

                <div className="tt-wie-actions">
                    <button
                        type="button"
                        className="menu_button menu_button_icon tt-wie-btn tt-wie-btn-primary"
                        disabled={saving}
                        onClick={() => void saveL1()}
                    >
                        <i className="fa-solid fa-floppy-disk" aria-hidden="true" />
                        <span>{saving ? tr('Saving…') : tr('Save L1')}</span>
                    </button>
                </div>
            </div>

            <details className="tt-wie-disclosure">
                <summary className="tt-wie-disclosure-summary">
                    <span>{tr('L2 original text')}</span>
                    <span className="tt-wie-muted-text">
                        {fill(tr('{tokens} tok'), { tokens: formatTokenCount(entry.tokenCount) })}
                    </span>
                </summary>
                <div className="tt-wie-disclosure-body">
                    <div className="tt-wie-actions">
                        <button
                            type="button"
                            className="menu_button menu_button_icon tt-wie-btn"
                            onClick={() => void actions.copyText(entry.content)}
                        >
                            <i className="fa-solid fa-copy" aria-hidden="true" />
                            <span>{tr('Copy')}</span>
                        </button>
                    </div>
                    <pre className="tt-wie-code">{entry.content}</pre>
                </div>
            </details>
        </article>
    );
}
