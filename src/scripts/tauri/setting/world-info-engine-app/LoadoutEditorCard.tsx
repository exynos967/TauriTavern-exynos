import { useMemo } from 'react';

import { clipText, fill } from './format';
import type { Translate, WorldInfoBook } from './WorldInfoEngineContract';

export type LoadoutEditorState = {
    mode: 'create' | 'edit';
    id: string | null;
    name: string;
    selectedBooks: ReadonlySet<string>;
    search: string;
    validationError: string;
};

type LoadoutEditorCardProps = {
    editor: LoadoutEditorState;
    books: readonly WorldInfoBook[];
    booksLoaded: boolean;
    busy: boolean;
    tr: Translate;
    onChange: (updater: (current: LoadoutEditorState) => LoadoutEditorState) => void;
    onSave: () => void;
    onCancel: () => void;
};

function toggledSet(source: ReadonlySet<string>, item: string, checked: boolean): ReadonlySet<string> {
    const next = new Set(source);
    if (checked) {
        next.add(item);
    } else {
        next.delete(item);
    }
    return next;
}

export function LoadoutEditorCard({
    editor,
    books,
    booksLoaded,
    busy,
    tr,
    onChange,
    onSave,
    onCancel,
}: LoadoutEditorCardProps) {
    const bookOptions = useMemo(() => {
        const needle = editor.search.trim().toLowerCase();
        const items: { name: string; displayName: string; entryCount: number | null; missing: boolean }[] = [];
        const seen = new Set<string>();
        for (const book of books) {
            seen.add(book.name);
            const display = book.displayName || book.name;
            if (!needle || display.toLowerCase().includes(needle) || book.name.toLowerCase().includes(needle)) {
                items.push({ name: book.name, displayName: display, entryCount: book.entryCount, missing: false });
            }
        }
        for (const selectedName of editor.selectedBooks) {
            if (!seen.has(selectedName) && (!needle || selectedName.toLowerCase().includes(needle))) {
                items.push({
                    name: selectedName,
                    displayName: selectedName,
                    entryCount: null,
                    missing: booksLoaded,
                });
            }
        }
        return items;
    }, [books, booksLoaded, editor.search, editor.selectedBooks]);

    return (
        <div className="tt-wie-card tt-wie-editor-card">
            <div className="tt-wie-card-header">
                <h3 className="tt-wie-card-title">
                    {editor.mode === 'create' ? tr('New loadout') : tr('Edit loadout')}
                </h3>
                <span className="tt-wie-pill">
                    {fill(tr('{count} selected'), { count: editor.selectedBooks.size })}
                </span>
            </div>

            <div className="tt-wie-form-row">
                <label className="tt-wie-field">
                    <span className="tt-wie-field-label">{tr('Loadout name')}</span>
                    <input
                        type="text"
                        className="text_pole tt-wie-input"
                        value={editor.name}
                        placeholder={tr('e.g. Fantasy Campaign')}
                        onChange={event => onChange(prev => ({
                            ...prev,
                            name: event.target.value,
                            validationError: '',
                        }))}
                    />
                </label>
            </div>

            <div className="tt-wie-editor-toolbar">
                <input
                    type="search"
                    className="text_pole tt-wie-input tt-wie-search-input"
                    aria-label={tr('Filter worldbooks')}
                    placeholder={tr('Filter worldbooks…')}
                    value={editor.search}
                    onChange={event => onChange(prev => ({ ...prev, search: event.target.value }))}
                />
                <div className="tt-wie-actions">
                    <button
                        type="button"
                        className="menu_button tt-wie-btn"
                        disabled={bookOptions.length === 0}
                        onClick={() => onChange((prev) => {
                            const next = new Set(prev.selectedBooks);
                            for (const option of bookOptions) {
                                next.add(option.name);
                            }
                            return { ...prev, selectedBooks: next };
                        })}
                    >
                        {tr('Select all matching')}
                    </button>
                    <button
                        type="button"
                        className="menu_button tt-wie-btn"
                        disabled={editor.selectedBooks.size === 0}
                        onClick={() => onChange(prev => ({ ...prev, selectedBooks: new Set() }))}
                    >
                        {tr('Clear selection')}
                    </button>
                </div>
            </div>

            <div className="tt-wie-book-checklist" role="group" aria-label={tr('Worldbooks')}>
                {bookOptions.length === 0 ? (
                    <p className="tt-wie-muted-text">{tr('No matching worldbooks.')}</p>
                ) : (
                    bookOptions.map(item => (
                        <label key={item.name} className="tt-wie-book-option">
                            <input
                                type="checkbox"
                                checked={editor.selectedBooks.has(item.name)}
                                onChange={event => onChange(prev => ({
                                    ...prev,
                                    selectedBooks: toggledSet(prev.selectedBooks, item.name, event.target.checked),
                                }))}
                            />
                            <span className="tt-wie-book-option-name">
                                {clipText(item.displayName, 64)}
                            </span>
                            {item.missing ? (
                                <span className="tt-wie-pill tt-wie-pill-warning">{tr('Missing')}</span>
                            ) : item.entryCount !== null ? (
                                <span className="tt-wie-book-option-meta">
                                    {fill(tr('{count} entries'), { count: item.entryCount })}
                                </span>
                            ) : null}
                        </label>
                    ))
                )}
            </div>

            {editor.validationError && (
                <output className="tt-wie-banner tt-wie-banner-error" role="alert">
                    {editor.validationError}
                </output>
            )}

            <div className="tt-wie-actions">
                <button
                    type="button"
                    className="menu_button menu_button_icon tt-wie-btn tt-wie-btn-primary"
                    disabled={busy}
                    onClick={onSave}
                >
                    <i className="fa-solid fa-floppy-disk" aria-hidden="true" />
                    <span>{tr('Save loadout')}</span>
                </button>
                <button
                    type="button"
                    className="menu_button tt-wie-btn"
                    disabled={busy}
                    onClick={onCancel}
                >
                    {tr('Cancel')}
                </button>
            </div>
        </div>
    );
}
