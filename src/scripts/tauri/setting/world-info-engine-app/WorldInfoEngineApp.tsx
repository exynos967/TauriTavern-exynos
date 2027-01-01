import { useEffect, useRef, useState, type KeyboardEvent } from 'react';

import { assertMountElement, mountStrictRoot } from '../../ui/mount';

import { ChatStateTab } from './ChatStateTab';
import { CompilerTab, type ActiveCompileJob, type CompileActionKind } from './CompilerTab';
import { fill, formatTokenCount } from './format';
import { HealthCheckTab, type HealthCheckPersistedState } from './HealthCheckTab';
import { LoadoutsTab } from './LoadoutsTab';
import {
    validateWorldInfoEngineBoundary,
    type Translate,
    type WorldCompilerCompileResult,
    type WorldInfoBook,
    type WorldInfoEngineHandle,
    type WorldInfoEngineOptions,
} from './WorldInfoEngineContract';
import { WorldInfoTab, type EntriesTarget } from './WorldInfoTab';

type TabId = 'loadouts' | 'health' | 'entries' | 'compiler' | 'state';

const TAB_ORDER: readonly TabId[] = ['loadouts', 'health', 'entries', 'compiler', 'state'];

function formatCompileSummary(result: WorldCompilerCompileResult, tr: Translate): string {
    const totalTokens = result.llmPromptTokens + result.llmCompletionTokens;
    const params = {
        book: result.bookName,
        llm: result.entriesCompiledLlm,
        local: result.entriesCompiledLocal,
        cached: result.entriesSkippedCached,
        units: result.unitsProduced,
        vectors: result.unitVectorsSynced,
        tokens: formatTokenCount(totalTokens),
    };
    if (totalTokens > 0) {
        return fill(
            tr('Compile finished for "{book}": {llm} LLM, {local} local, {cached} cached, {units} units, {vectors} vectors synced ({tokens} LLM tokens).'),
            params,
        );
    }
    return fill(
        tr('Compile finished for "{book}": {llm} LLM, {local} local, {cached} cached, {units} units, {vectors} vectors synced.'),
        params,
    );
}

export function WorldInfoEngineApp({ options }: { options: WorldInfoEngineOptions }) {
    const { engine, state, loadouts, actions, tr, initialBook } = options;
    const trimmedInitialBook = initialBook?.trim() ?? '';

    const [activeTab, setActiveTab] = useState<TabId>(() => (
        trimmedInitialBook ? 'entries' : 'loadouts'
    ));
    const [books, setBooks] = useState<WorldInfoBook[]>([]);
    const [booksLoaded, setBooksLoaded] = useState(false);
    const [booksError, setBooksError] = useState('');
    const [activeBooks, setActiveBooks] = useState<string[]>(() => loadouts.getActiveBooks());
    const [entriesTarget, setEntriesTarget] = useState<EntriesTarget>(() => ({
        book: trimmedInitialBook,
        uid: null,
        nonce: 0,
    }));
    const [healthState, setHealthState] = useState<HealthCheckPersistedState>(() => ({
        scope: trimmedInitialBook ? 'single' : activeBooks.length > 0 ? 'active' : 'single',
        pickedBook: trimmedInitialBook,
        report: null,
        failedBooks: [],
        severityFilter: 'all',
    }));
    const [activeCompileJob, setActiveCompileJob] = useState<ActiveCompileJob | null>(null);
    const [compileFeedback, setCompileFeedback] = useState('');
    const [compileError, setCompileError] = useState('');
    const [compileDiagnostics, setCompileDiagnostics] = useState<string[]>([]);
    const [compilerRefreshTick, setCompilerRefreshTick] = useState(0);

    const booksEpochRef = useRef(0);
    const compileEpochRef = useRef(0);
    const compileInFlightRef = useRef(false);

    useEffect(() => () => {
        compileEpochRef.current += 1;
        compileInFlightRef.current = false;
    }, []);

    useEffect(() => {
        const epoch = ++booksEpochRef.current;
        void engine.listBooks().then(
            (rows) => {
                if (epoch !== booksEpochRef.current) {
                    return;
                }
                setBooks(rows);
                setBooksLoaded(true);
                setBooksError('');
            },
            (reason: unknown) => {
                if (epoch !== booksEpochRef.current) {
                    return;
                }
                setBooksLoaded(false);
                setBooksError(actions.errorText(reason) || tr('Failed to load worldbooks.'));
            },
        );
        return () => {
            booksEpochRef.current += 1;
        };
    }, [actions, engine, tr]);

    const jumpToEntry = (book: string, uid: number | null) => {
        setEntriesTarget(prev => ({ book, uid, nonce: prev.nonce + 1 }));
        setActiveTab('entries');
    };

    const runCompileBook = (bookName: string, kind: CompileActionKind) => {
        if (compileInFlightRef.current) {
            return;
        }
        const compileBook = engine.compileBook;
        if (!compileBook) {
            setCompileError(tr('World Compiler API is unavailable in this host build.'));
            return;
        }
        const compileEpoch = ++compileEpochRef.current;
        compileInFlightRef.current = true;
        setActiveCompileJob({ bookName, kind });
        setCompileFeedback('');
        setCompileDiagnostics([]);
        setCompileError('');

        void compileBook({
            bookName,
            useLlm: kind === 'llm',
            forceRecompile: kind === 'force',
            syncVectors: true,
        }).then(
            (result) => {
                if (compileEpoch !== compileEpochRef.current) {
                    return;
                }
                compileInFlightRef.current = false;
                setActiveCompileJob(null);
                setCompileFeedback(formatCompileSummary(result, tr));
                setCompileDiagnostics(result.diagnostics.filter(line => line.trim().length > 0));
                setCompilerRefreshTick(tick => tick + 1);
            },
            (reason: unknown) => {
                if (compileEpoch !== compileEpochRef.current) {
                    return;
                }
                compileInFlightRef.current = false;
                setActiveCompileJob(null);
                setCompileError(
                    actions.errorText(reason) || fill(tr('Failed to compile "{book}".'), { book: bookName }),
                );
            },
        );
    };

    const tabs: readonly { id: TabId; icon: string; label: string }[] = [
        { id: 'loadouts', icon: 'fa-layer-group', label: tr('Loadouts') },
        { id: 'health', icon: 'fa-heart-pulse', label: tr('Health Check') },
        { id: 'entries', icon: 'fa-book-open', label: tr('Entries') },
        { id: 'compiler', icon: 'fa-microchip', label: tr('Compiler') },
        { id: 'state', icon: 'fa-code-branch', label: tr('Branch State') },
    ];

    const handleTabKeyDown = (event: KeyboardEvent<HTMLButtonElement>) => {
        const currentIndex = TAB_ORDER.indexOf(activeTab);
        if (currentIndex < 0) {
            return;
        }
        let nextIndex = -1;
        if (event.key === 'ArrowRight') {
            nextIndex = (currentIndex + 1) % TAB_ORDER.length;
        } else if (event.key === 'ArrowLeft') {
            nextIndex = (currentIndex - 1 + TAB_ORDER.length) % TAB_ORDER.length;
        } else if (event.key === 'Home') {
            nextIndex = 0;
        } else if (event.key === 'End') {
            nextIndex = TAB_ORDER.length - 1;
        }
        if (nextIndex >= 0) {
            const nextId = TAB_ORDER[nextIndex];
            if (nextId) {
                event.preventDefault();
                setActiveTab(nextId);
                document.getElementById(`tt-wie-tab-${nextId}`)?.focus();
            }
        }
    };

    return (
        <div className="tt-wie-root">
            <header className="tt-wie-header">
                <div className="tt-wie-title-row">
                    <h2 className="tt-wie-heading">{tr('World Info Engine')}</h2>
                    <div
                        className="tt-wie-tabs"
                        role="tablist"
                        aria-label={tr('World Info Engine sections')}
                    >
                        {tabs.map((tab) => {
                            const isActive = activeTab === tab.id;
                            return (
                                <button
                                    key={tab.id}
                                    id={`tt-wie-tab-${tab.id}`}
                                    type="button"
                                    role="tab"
                                    className="tt-wie-tab"
                                    aria-selected={isActive}
                                    aria-controls={isActive ? `tt-wie-panel-${tab.id}` : undefined}
                                    tabIndex={isActive ? 0 : -1}
                                    onKeyDown={handleTabKeyDown}
                                    onClick={() => setActiveTab(tab.id)}
                                >
                                    <i className={`fa-solid ${tab.icon}`} aria-hidden="true" />
                                    <span>{tab.label}</span>
                                </button>
                            );
                        })}
                    </div>
                </div>
                {booksError && (
                    <output className="tt-wie-banner tt-wie-banner-error" role="alert">
                        {booksError}
                    </output>
                )}
            </header>

            <div
                className="tt-wie-scroll"
                role="tabpanel"
                id={`tt-wie-panel-${activeTab}`}
                aria-labelledby={`tt-wie-tab-${activeTab}`}
            >
                {activeTab === 'loadouts' && (
                    <LoadoutsTab
                        books={books}
                        booksLoaded={booksLoaded}
                        booksError={booksError}
                        activeBooks={activeBooks}
                        loadouts={loadouts}
                        actions={actions}
                        tr={tr}
                        onActiveBooksChange={setActiveBooks}
                        onOpenBook={(book) => jumpToEntry(book, null)}
                    />
                )}
                {activeTab === 'health' && (
                    <HealthCheckTab
                        books={books}
                        booksLoaded={booksLoaded}
                        activeBooks={activeBooks}
                        state={healthState}
                        onStateChange={setHealthState}
                        engine={engine}
                        actions={actions}
                        tr={tr}
                        onInspectEntry={jumpToEntry}
                    />
                )}
                {activeTab === 'entries' && (
                    <WorldInfoTab
                        key={entriesTarget.nonce}
                        books={books}
                        target={entriesTarget}
                        engine={engine}
                        actions={actions}
                        tr={tr}
                    />
                )}
                {activeTab === 'compiler' && (
                    <CompilerTab
                        activeBooks={activeBooks}
                        engine={engine}
                        actions={actions}
                        tr={tr}
                        activeCompileJob={activeCompileJob}
                        compileFeedback={compileFeedback}
                        compileError={compileError}
                        compileDiagnostics={compileDiagnostics}
                        compilerRefreshTick={compilerRefreshTick}
                        onCompileBook={runCompileBook}
                        onRequestRefresh={() => setCompilerRefreshTick(tick => tick + 1)}
                    />
                )}
                {activeTab === 'state' && (
                    <ChatStateTab
                        state={state}
                        actions={actions}
                        tr={tr}
                    />
                )}
            </div>
        </div>
    );
}

export function mountTauriTavernWorldInfoEngineApp(
    mount: unknown,
    options: unknown,
): WorldInfoEngineHandle {
    const element = assertMountElement(mount, 'World Info Engine mount element is required');
    validateWorldInfoEngineBoundary(options);
    const { unmount } = mountStrictRoot(element, <WorldInfoEngineApp options={options} />);
    return { unmount };
}
