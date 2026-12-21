import { useEffect, useState, type ChangeEvent, type FormEvent } from 'react';
import { toErrorMessage } from '../store/storeHelpers.ts';
import type { NativeShellMode, NativeShellStore } from '../types.ts';

export type CharacterModalTab = 'import' | 'create';

export type CharacterLibraryModalProps = {
    open: boolean;
    initialTab: CharacterModalTab;
    mode: NativeShellMode;
    store: NativeShellStore;
    onClose: () => void;
};

export function CharacterLibraryModal({
    open,
    initialTab,
    mode,
    store,
    onClose,
}: CharacterLibraryModalProps) {
    const [tab, setTab] = useState<CharacterModalTab>(initialTab);
    const [busy, setBusy] = useState(false);
    const [error, setError] = useState<string | null>(null);
    const [selectedFile, setSelectedFile] = useState<File | null>(null);

    const [name, setName] = useState('');
    const [description, setDescription] = useState('');
    const [firstMes, setFirstMes] = useState('');
    const [personality, setPersonality] = useState('');
    const [scenario, setScenario] = useState('');
    const [systemPrompt, setSystemPrompt] = useState('');

    useEffect(() => {
        if (!open) return;
        const onKeyDown = (event: KeyboardEvent) => {
            if (event.key === 'Escape' && !busy) onClose();
        };
        window.addEventListener('keydown', onKeyDown);
        return () => window.removeEventListener('keydown', onKeyDown);
    }, [open, busy, onClose]);

    if (!open) return null;

    const handleFileChange = (event: ChangeEvent<HTMLInputElement>) => {
        const file = event.target.files?.[0] ?? null;
        setSelectedFile(file);
        setError(null);
    };

    const handleImportSelectedFile = async () => {
        if (!selectedFile) {
            setError('Choose a PNG or JSON character card file first.');
            return;
        }
        setBusy(true);
        setError(null);
        try {
            const buffer = await selectedFile.arrayBuffer();
            const created = await store.client.importCharacterBytes({
                fileName: selectedFile.name,
                bytes: new Uint8Array(buffer),
            });
            await store.refreshCharactersAndSelect(created.avatar);
            onClose();
        } catch (err) {
            setError(toErrorMessage(err));
        } finally {
            setBusy(false);
        }
    };

    const handlePickNativeFiles = async () => {
        setBusy(true);
        setError(null);
        try {
            const imported = await store.client.pickAndImportCharacters();
            const last = imported[imported.length - 1];
            if (last) {
                await store.refreshCharactersAndSelect(last.avatar);
                onClose();
            }
        } catch (err) {
            setError(toErrorMessage(err));
        } finally {
            setBusy(false);
        }
    };

    const handleCreateSubmit = async (event: FormEvent<HTMLFormElement>) => {
        event.preventDefault();
        const trimmedName = name.trim();
        if (!trimmedName) {
            setError('Character name is required.');
            return;
        }
        setBusy(true);
        setError(null);
        try {
            const created = await store.client.createCharacter({
                name: trimmedName,
                description: description.trim(),
                firstMes: firstMes.trim(),
                personality: personality.trim(),
                scenario: scenario.trim(),
                systemPrompt: systemPrompt.trim(),
            });
            await store.refreshCharactersAndSelect(created.avatar);
            onClose();
        } catch (err) {
            setError(toErrorMessage(err));
        } finally {
            setBusy(false);
        }
    };

    return (
        <div className="tt-ns-modal-layer">
            <button
                type="button"
                className="tt-ns-modal-backdrop"
                aria-label="Close character dialog"
                disabled={busy}
                onClick={onClose}
            />
            <div
                className="tt-ns-modal-card"
                role="dialog"
                aria-modal="true"
                aria-labelledby="tt-char-modal-title"
            >
                <div className="tt-ns-card-header">
                    <h2 id="tt-char-modal-title" className="tt-ns-card-title">Character Library</h2>
                    <button
                        type="button"
                        className="tt-ns-icon-btn"
                        aria-label="Close dialog"
                        disabled={busy}
                        onClick={onClose}
                    >
                        ✕
                    </button>
                </div>

                <div className="tt-ns-tab-strip" role="tablist" aria-label="Character creation mode">
                    <button
                        type="button"
                        role="tab"
                        aria-selected={tab === 'import'}
                        className={`tt-ns-tab-btn${tab === 'import' ? ' is-active' : ''}`}
                        disabled={busy}
                        onClick={() => { setTab('import'); setError(null); }}
                    >
                        Import Card
                    </button>
                    <button
                        type="button"
                        role="tab"
                        aria-selected={tab === 'create'}
                        className={`tt-ns-tab-btn${tab === 'create' ? ' is-active' : ''}`}
                        disabled={busy}
                        onClick={() => { setTab('create'); setError(null); }}
                    >
                        Create Character
                    </button>
                </div>

                {error ? (
                    <div className="tt-ns-alert-inline is-danger" role="alert">
                        {error}
                    </div>
                ) : null}

                {tab === 'import' ? (
                    <div className="tt-ns-field" role="tabpanel" aria-label="Import character card">
                        <label htmlFor="tt-char-import-file" className="tt-ns-field-label">
                            Character Card File (.png or .json)
                        </label>
                        <input
                            id="tt-char-import-file"
                            type="file"
                            accept=".png,.json"
                            className="tt-ns-input"
                            disabled={busy}
                            onChange={handleFileChange}
                        />
                        {selectedFile ? (
                            <span className="tt-ns-item-sub">
                                Selected: {selectedFile.name} ({selectedFile.size} bytes)
                            </span>
                        ) : (
                            <span className="tt-ns-item-sub">
                                Supports SillyTavern V1/V2/V3 PNG cards and JSON card files.
                            </span>
                        )}
                        <div className="tt-ns-row-between" style={{ marginTop: '8px' }}>
                            {mode === 'tauri' ? (
                                <button
                                    type="button"
                                    className="tt-ns-btn"
                                    disabled={busy}
                                    onClick={() => { void handlePickNativeFiles(); }}
                                >
                                    Pick Native File…
                                </button>
                            ) : <span />}
                            <div className="tt-ns-row">
                                <button type="button" className="tt-ns-btn" disabled={busy} onClick={onClose}>
                                    Cancel
                                </button>
                                <button
                                    type="button"
                                    className="tt-ns-btn is-primary"
                                    disabled={busy || !selectedFile}
                                    onClick={() => { void handleImportSelectedFile(); }}
                                >
                                    {busy ? 'Importing…' : 'Import Card'}
                                </button>
                            </div>
                        </div>
                    </div>
                ) : (
                    <form
                        className="tt-ns-field"
                        role="tabpanel"
                        aria-label="Create new character"
                        onSubmit={(event) => { void handleCreateSubmit(event); }}
                    >
                        <div className="tt-ns-field">
                            <label htmlFor="tt-char-create-name" className="tt-ns-field-label">Name *</label>
                            <input
                                id="tt-char-create-name"
                                className="tt-ns-input"
                                placeholder="e.g. Seraphina"
                                value={name}
                                disabled={busy}
                                onChange={(e) => setName(e.target.value)}
                                required
                            />
                        </div>
                        <div className="tt-ns-field">
                            <label htmlFor="tt-char-create-desc" className="tt-ns-field-label">Description</label>
                            <textarea
                                id="tt-char-create-desc"
                                className="tt-ns-textarea"
                                placeholder="Appearance, background, and role…"
                                value={description}
                                disabled={busy}
                                onChange={(e) => setDescription(e.target.value)}
                            />
                        </div>
                        <div className="tt-ns-field">
                            <label htmlFor="tt-char-create-first-mes" className="tt-ns-field-label">First Message</label>
                            <textarea
                                id="tt-char-create-first-mes"
                                className="tt-ns-textarea"
                                placeholder="Opening greeting shown in new chats…"
                                value={firstMes}
                                disabled={busy}
                                onChange={(e) => setFirstMes(e.target.value)}
                            />
                        </div>
                        <div className="tt-ns-grid-2">
                            <div className="tt-ns-field">
                                <label htmlFor="tt-char-create-personality" className="tt-ns-field-label">Personality</label>
                                <input
                                    id="tt-char-create-personality"
                                    className="tt-ns-input"
                                    placeholder="Calm, observant, witty…"
                                    value={personality}
                                    disabled={busy}
                                    onChange={(e) => setPersonality(e.target.value)}
                                />
                            </div>
                            <div className="tt-ns-field">
                                <label htmlFor="tt-char-create-scenario" className="tt-ns-field-label">Scenario</label>
                                <input
                                    id="tt-char-create-scenario"
                                    className="tt-ns-input"
                                    placeholder="Current setting or premise…"
                                    value={scenario}
                                    disabled={busy}
                                    onChange={(e) => setScenario(e.target.value)}
                                />
                            </div>
                        </div>
                        <div className="tt-ns-field">
                            <label htmlFor="tt-char-create-sysprompt" className="tt-ns-field-label">System Prompt</label>
                            <textarea
                                id="tt-char-create-sysprompt"
                                className="tt-ns-textarea"
                                placeholder="Optional character-specific system instruction…"
                                value={systemPrompt}
                                disabled={busy}
                                onChange={(e) => setSystemPrompt(e.target.value)}
                            />
                        </div>
                        <div className="tt-ns-row" style={{ justifyContent: 'flex-end', marginTop: '6px' }}>
                            <button type="button" className="tt-ns-btn" disabled={busy} onClick={onClose}>
                                Cancel
                            </button>
                            <button type="submit" className="tt-ns-btn is-primary" disabled={busy || !name.trim()}>
                                {busy ? 'Creating…' : 'Create Character'}
                            </button>
                        </div>
                    </form>
                )}
            </div>
        </div>
    );
}
