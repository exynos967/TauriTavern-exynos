import { useState, type ReactNode } from 'react';
import { stripPng, toErrorMessage } from '../store/storeHelpers.ts';
import type { NativeShellState, NativeShellStore, NativeShellView } from '../types.ts';
import { CharacterLibraryModal, type CharacterModalTab } from './CharacterLibraryModal.tsx';

export type ShellLayoutProps = {
    state: NativeShellState;
    store: NativeShellStore;
    inspector: ReactNode;
    children: ReactNode;
};

type NavItem = {
    view: NativeShellView;
    label: string;
    fullTitle: string;
    glyph: string;
};

const NAV_ITEMS: readonly NavItem[] = [
    { view: 'chat', label: 'Chat', fullTitle: 'Chat Workspace', glyph: '💬' },
    { view: 'worldinfo', label: 'World', fullTitle: 'WorldInfo Studio', glyph: '📚' },
    { view: 'presets', label: 'Presets', fullTitle: 'Presets & EJS Workbench', glyph: '⚙' },
    { view: 'scripts', label: 'Scripts', fullTitle: 'TavernHelper Scripts', glyph: '⚡' },
    { view: 'agent', label: 'Agent', fullTitle: 'Agent & MCP Studio', glyph: '🤖' },
    { view: 'settings', label: 'Settings', fullTitle: 'Settings & Sync', glyph: '◈' },
];

const isNarrowViewport = (): boolean => typeof window !== 'undefined' && window.innerWidth <= 1024;

function characterInitial(name: string): string {
    const trimmed = name.trim();
    return trimmed ? trimmed.slice(0, 1).toUpperCase() : '?';
}

function triggerBytesDownload(bytes: Uint8Array, fileName: string, mimeType: string): void {
    if (typeof document === 'undefined' || typeof URL === 'undefined' || typeof URL.createObjectURL !== 'function') return;
    const blob = new Blob([bytes.slice()], { type: mimeType });
    const url = URL.createObjectURL(blob);
    const link = document.createElement('a');
    link.href = url;
    link.download = fileName;
    link.style.display = 'none';
    document.body.appendChild(link);
    link.click();
    link.remove();
    URL.revokeObjectURL(url);
}

export function ShellLayout({ state, store, inspector, children }: ShellLayoutProps) {
    const [modalState, setModalState] = useState<{ open: boolean; tab: CharacterModalTab; nonce: number }>({ open: false, tab: 'create', nonce: 0 });
    const [confirmDeleteAvatar, setConfirmDeleteAvatar] = useState<string | null>(null);
    const [charActionBusy, setCharActionBusy] = useState<string | null>(null);
    const [charActionNote, setCharActionNote] = useState<string | null>(null);

    const activeCharacter = state.characters.find((c) => c.avatar === state.selectedCharacterAvatar) ?? null;
    const activeNav = NAV_ITEMS.find((item) => item.view === state.activeView) ?? NAV_ITEMS[0];

    const openCharModal = (tab: CharacterModalTab) => {
        setCharActionNote(null);
        setModalState((prev) => ({ open: true, tab, nonce: prev.nonce + 1 }));
    };

    const handleExportCharacter = async (format: 'json' | 'png') => {
        if (!activeCharacter || charActionBusy) return;
        setCharActionBusy(format);
        setCharActionNote(null);
        try {
            const bytes = await store.client.exportCharacter({ name: activeCharacter.avatar, format });
            const stem = stripPng(activeCharacter.avatar) || activeCharacter.name;
            triggerBytesDownload(bytes, `${stem}.${format}`, format === 'png' ? 'image/png' : 'application/json');
            setCharActionNote(`Exported ${stem}.${format} (${bytes.byteLength} bytes)`);
        } catch (err) {
            setCharActionNote(`Export failed: ${toErrorMessage(err)}`);
        } finally {
            setCharActionBusy(null);
        }
    };

    const handleConfirmDeleteCharacter = async (avatar: string) => {
        if (charActionBusy) return;
        setCharActionBusy('delete');
        setCharActionNote(null);
        try {
            await store.client.deleteCharacter(avatar);
            setConfirmDeleteAvatar(null);
            await store.refreshCharactersAndSelect();
        } catch (err) {
            setCharActionNote(`Delete failed: ${toErrorMessage(err)}`);
        } finally {
            setCharActionBusy(null);
        }
    };

    const topbarTitle = state.activeView === 'chat' && activeCharacter
        ? activeCharacter.name
        : (activeNav?.fullTitle ?? 'TauriTavern Studio');

    const toggleTheme = () => {
        store.setTheme(state.theme === 'dark' ? 'light' : 'dark');
    };

    const handleToggleLeftDrawer = () => {
        if (!state.leftDrawerOpen && state.rightDrawerOpen && isNarrowViewport()) {
            store.toggleRightDrawer();
        }
        store.toggleLeftDrawer();
    };

    const handleToggleRightDrawer = () => {
        if (!state.rightDrawerOpen && state.leftDrawerOpen && isNarrowViewport()) {
            store.toggleLeftDrawer();
        }
        store.toggleRightDrawer();
    };

    const showLeftSidebar = state.leftDrawerOpen && state.activeView === 'chat';
    const showRightInspector = state.rightDrawerOpen && !(isNarrowViewport() && showLeftSidebar);
    const showBootstrapWarning = state.bootstrapStatus === 'degraded' || state.bootstrapWarnings.length > 0;
    const newChatDisabled = state.loading || state.isGenerating || !state.selectedCharacterAvatar;

    const handleCloseDrawers = () => {
        if (showLeftSidebar) store.toggleLeftDrawer();
        if (state.rightDrawerOpen) store.toggleRightDrawer();
    };

    return (
        <div className="tt-ns-app" data-tt-theme={state.theme}>
            <nav className="tt-ns-rail" aria-label="Primary Workspace Navigation">
                <div className="tt-ns-rail-brand" aria-hidden="true">TT</div>

                <div className="tt-ns-rail-nav">
                    {NAV_ITEMS.map((item) => {
                        const isActive = state.activeView === item.view;
                        return (
                            <button
                                key={item.view}
                                type="button"
                                className={`tt-ns-rail-btn${isActive ? ' is-active' : ''}`}
                                aria-label={item.fullTitle}
                                aria-current={isActive ? 'page' : undefined}
                                title={item.fullTitle}
                                onClick={() => store.setView(item.view)}
                            >
                                <span aria-hidden="true">{item.glyph}</span>
                                <span>{item.label}</span>
                            </button>
                        );
                    })}
                </div>

                <div className="tt-ns-rail-footer">
                    <button
                        type="button"
                        className="tt-ns-rail-btn"
                        aria-label={`Switch to ${state.theme === 'dark' ? 'light' : 'dark'} theme`}
                        title="Toggle Theme"
                        onClick={toggleTheme}
                    >
                        <span aria-hidden="true">{state.theme === 'dark' ? '☀' : '☾'}</span>
                        <span>Theme</span>
                    </button>
                    <button
                        type="button"
                        className={`tt-ns-rail-btn${state.rightDrawerOpen ? ' is-active' : ''}`}
                        aria-label="Toggle Right Inspector"
                        aria-pressed={state.rightDrawerOpen}
                        title="Toggle Right Inspector"
                        onClick={handleToggleRightDrawer}
                    >
                        <span aria-hidden="true">◫</span>
                        <span>Panel</span>
                    </button>
                </div>
            </nav>

            {(showLeftSidebar || state.rightDrawerOpen) ? (
                <button
                    type="button"
                    className="tt-ns-drawer-backdrop"
                    aria-label="Close active drawer"
                    onClick={handleCloseDrawers}
                />
            ) : null}

            {showLeftSidebar ? (
                <aside className="tt-ns-sidebar" aria-label="Character and Chat Library">
                    <div className="tt-ns-sidebar-header">
                        <h2 className="tt-ns-sidebar-title">Library</h2>
                        <button
                            type="button"
                            className="tt-ns-icon-btn"
                            aria-label="Collapse Library Sidebar"
                            onClick={handleToggleLeftDrawer}
                        >
                            ✕
                        </button>
                    </div>

                    <div className="tt-ns-sidebar-scroll">
                        <div>
                            <div className="tt-ns-section-header">
                                <h3 className="tt-ns-section-label">Characters ({state.characters.length})</h3>
                                <div className="tt-ns-row">
                                    <button
                                        type="button"
                                        className="tt-ns-btn is-sm"
                                        disabled={state.isGenerating}
                                        onClick={() => openCharModal('import')}
                                    >
                                        + Import
                                    </button>
                                    <button
                                        type="button"
                                        className="tt-ns-btn is-sm is-primary"
                                        disabled={state.isGenerating}
                                        onClick={() => openCharModal('create')}
                                    >
                                        + New
                                    </button>
                                </div>
                            </div>
                            <ul className="tt-ns-list">
                                {state.characters.map((character) => {
                                    const active = character.avatar === state.selectedCharacterAvatar;
                                    const subtitle = character.worldBook
                                        || (character.chatCount !== null ? `${character.chatCount} chat(s)` : 'Character');
                                    return (
                                        <li key={character.avatar}>
                                            <button
                                                type="button"
                                                className={`tt-ns-list-item-btn${active ? ' is-active' : ''}`}
                                                onClick={() => { void store.selectCharacter(character.avatar).catch(() => {}); }}
                                            >
                                                <span className="tt-ns-avatar-badge" aria-hidden="true">
                                                    {characterInitial(character.name)}
                                                </span>
                                                <span className="tt-ns-item-meta">
                                                    <span className="tt-ns-item-title">{character.name}</span>
                                                    <span className="tt-ns-item-sub">{subtitle}</span>
                                                </span>
                                            </button>
                                        </li>
                                    );
                                })}
                                {state.characters.length === 0 ? (
                                    <li className="tt-ns-item-sub">No characters available.</li>
                                ) : null}
                            </ul>
                        </div>

                        <div>
                            <div className="tt-ns-section-header">
                                <h3 className="tt-ns-section-label">Chats ({state.chats.length})</h3>
                                <button
                                    type="button"
                                    className="tt-ns-btn is-sm is-primary"
                                    disabled={newChatDisabled}
                                    onClick={() => { void store.createNewChat().catch(() => {}); }}
                                >
                                    + New Chat
                                </button>
                            </div>
                            <ul className="tt-ns-list">
                                {state.chats.map((chat) => {
                                    const active = chat.fileName === state.selectedChatFile;
                                    return (
                                        <li key={chat.fileName}>
                                            <button
                                                type="button"
                                                className={`tt-ns-list-item-btn${active ? ' is-active' : ''}`}
                                                onClick={() => { void store.selectChat(chat.fileName).catch(() => {}); }}
                                            >
                                                <span className="tt-ns-item-meta">
                                                    <span className="tt-ns-item-title">{chat.fileName}</span>
                                                    <span className="tt-ns-item-sub">
                                                        {chat.messageCount} msgs · {chat.lastMessage || 'Empty chat'}
                                                    </span>
                                                </span>
                                            </button>
                                        </li>
                                    );
                                })}
                                {state.chats.length === 0 ? (
                                    <li className="tt-ns-item-sub">No chats for this character yet.</li>
                                ) : null}
                            </ul>
                        </div>

                        {activeCharacter ? (
                            <div className="tt-ns-card">
                                <div className="tt-ns-row-between">
                                    <span className="tt-ns-item-title">{activeCharacter.name}</span>
                                    {activeCharacter.worldBook ? (
                                        <span className="tt-ns-pill is-accent">{activeCharacter.worldBook}</span>
                                    ) : null}
                                </div>
                                {activeCharacter.tags.length > 0 ? (
                                    <div className="tt-ns-row">
                                        {activeCharacter.tags.map((tag) => (
                                            <span key={tag} className="tt-ns-pill">{tag}</span>
                                        ))}
                                    </div>
                                ) : null}
                                {activeCharacter.description ? (
                                    <span className="tt-ns-item-sub">{activeCharacter.description}</span>
                                ) : null}
                                {charActionNote ? (
                                    <span className="tt-ns-item-sub" aria-live="polite">{charActionNote}</span>
                                ) : null}
                                <div className="tt-ns-row">
                                    <button
                                        type="button"
                                        className="tt-ns-btn is-sm"
                                        disabled={charActionBusy !== null}
                                        onClick={() => { void handleExportCharacter('json'); }}
                                    >
                                        {charActionBusy === 'json' ? 'Exporting…' : 'Export JSON'}
                                    </button>
                                    <button
                                        type="button"
                                        className="tt-ns-btn is-sm"
                                        disabled={charActionBusy !== null}
                                        onClick={() => { void handleExportCharacter('png'); }}
                                    >
                                        {charActionBusy === 'png' ? 'Exporting…' : 'Export PNG'}
                                    </button>
                                    {confirmDeleteAvatar === activeCharacter.avatar ? (
                                        <>
                                            <button
                                                type="button"
                                                className="tt-ns-btn is-sm is-danger"
                                                disabled={charActionBusy !== null}
                                                onClick={() => { void handleConfirmDeleteCharacter(activeCharacter.avatar); }}
                                            >
                                                {charActionBusy === 'delete' ? 'Deleting…' : 'Confirm Delete'}
                                            </button>
                                            <button
                                                type="button"
                                                className="tt-ns-btn is-sm"
                                                disabled={charActionBusy !== null}
                                                onClick={() => setConfirmDeleteAvatar(null)}
                                            >
                                                Cancel
                                            </button>
                                        </>
                                    ) : (
                                        <button
                                            type="button"
                                            className="tt-ns-btn is-sm is-danger"
                                            disabled={charActionBusy !== null || state.isGenerating}
                                            onClick={() => setConfirmDeleteAvatar(activeCharacter.avatar)}
                                        >
                                            Delete
                                        </button>
                                    )}
                                </div>
                            </div>
                        ) : null}
                    </div>
                </aside>
            ) : null}

            <div className="tt-ns-main">
                <header className="tt-ns-topbar">
                    <div className="tt-ns-topbar-left">
                        <button
                            type="button"
                            className="tt-ns-icon-btn"
                            aria-label="Toggle Left Library Sidebar"
                            aria-pressed={state.leftDrawerOpen}
                            onClick={handleToggleLeftDrawer}
                        >
                            ☰
                        </button>
                        <h1 className="tt-ns-topbar-title">{topbarTitle}</h1>
                        {state.selectedPresetName ? (
                            <span className="tt-ns-pill is-accent" title="Active Preset">{state.selectedPresetName}</span>
                        ) : null}
                        {state.selectedWorldBook ? (
                            <span className="tt-ns-pill is-info" title="Active Worldbook">{state.selectedWorldBook}</span>
                        ) : null}
                    </div>

                    <div className="tt-ns-topbar-right">
                        <span className={`tt-ns-pill ${state.mode === 'tauri' ? 'is-success' : 'is-info'}`}>
                            {state.mode === 'tauri' ? 'Native IPC' : 'Preview'}
                        </span>
                        <button type="button" className="tt-ns-btn is-sm" onClick={toggleTheme}>
                            {state.theme === 'dark' ? 'Dark' : 'Light'}
                        </button>
                        <button
                            type="button"
                            className={`tt-ns-btn is-sm${state.rightDrawerOpen ? ' is-primary' : ''}`}
                            aria-pressed={state.rightDrawerOpen}
                            onClick={handleToggleRightDrawer}
                        >
                            Inspector
                        </button>
                    </div>
                </header>

                {showBootstrapWarning ? (
                    <div className="tt-ns-warning-bar" role="region" aria-label="Bootstrap subsystem warnings">
                        <span>
                            <strong>Degraded bootstrap:</strong>{' '}
                            {state.bootstrapWarnings.length > 0
                                ? state.bootstrapWarnings.join(' · ')
                                : 'One or more subsystems started with warnings.'}
                        </span>
                    </div>
                ) : null}

                {state.error ? (
                    <div className="tt-ns-error-bar" role="alert">
                        <span>{state.error}</span>
                        <button type="button" className="tt-ns-btn is-sm is-danger" onClick={() => store.clearError()}>
                            Dismiss
                        </button>
                    </div>
                ) : null}

                <main className="tt-ns-workspace-body">{children}</main>
            </div>

            {showRightInspector ? inspector : null}
            <CharacterLibraryModal
                key={modalState.nonce}
                open={modalState.open}
                initialTab={modalState.tab}
                mode={state.mode}
                store={store}
                onClose={() => setModalState((prev) => ({ ...prev, open: false }))}
            />
        </div>
    );
}
