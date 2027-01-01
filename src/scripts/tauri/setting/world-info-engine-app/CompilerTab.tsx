import { useEffect, useMemo, useRef, useState } from 'react';

import { clipText, fill, formatCompactTokens } from './format';
import type {
    Translate,
    WorldCompilerBookStatus,
    WorldCompilerLlmRouteSource,
    WorldCompilerStatus,
    WorldInfoEngineActions,
    WorldInfoEngineClient,
} from './WorldInfoEngineContract';

export type CompileActionKind = 'local' | 'llm' | 'force';

export type ActiveCompileJob = {
    bookName: string;
    kind: CompileActionKind;
};

export type CompilerTabProps = {
    activeBooks: readonly string[];
    engine: WorldInfoEngineClient;
    actions: WorldInfoEngineActions;
    tr: Translate;
    activeCompileJob: ActiveCompileJob | null;
    compileFeedback: string;
    compileError: string;
    compileDiagnostics: readonly string[];
    compilerRefreshTick: number;
    onCompileBook: (bookName: string, kind: CompileActionKind) => void;
    onRequestRefresh: () => void;
};

type CompilerScope = 'active' | 'all';

type LoadedCompilerStatus = {
    scope: CompilerScope;
    activeBooksKey: string;
    requestKey: string;
    status: WorldCompilerStatus | null;
    error: string;
};

const ROUTE_PILL_CLASS: Record<WorldCompilerLlmRouteSource, string> = {
    secondary_api: 'tt-wie-pill tt-wie-pill-accent',
    chat_fallback: 'tt-wie-pill tt-wie-pill-warning',
    invalid_secondary_api: 'tt-wie-pill tt-wie-pill-error',
    unavailable: 'tt-wie-pill tt-wie-pill-muted',
};

function modeBadge(mode: WorldCompilerStatus['mode'], tr: Translate): { label: string; className: string } {
    switch (mode) {
        case 'compiler_llm': return { label: tr('LLM + Agent'), className: 'tt-wie-pill tt-wie-pill-accent' };
        case 'compiler_local': return { label: tr('Local Fallback'), className: 'tt-wie-pill tt-wie-pill-info' };
        case 'legacy': return { label: tr('Legacy'), className: 'tt-wie-pill tt-wie-pill-muted' };
    }
}

function embeddingBadge(status: WorldCompilerStatus, tr: Translate): { label: string; className: string } {
    const model = status.embeddingModel?.trim() ?? '';
    if (!model) {
        return { label: tr('Embedding: Not configured'), className: 'tt-wie-pill tt-wie-pill-warning' };
    }
    return status.embeddingSource === 'remote'
        ? { label: fill(tr('Remote: {model}'), { model: clipText(model, 40) }), className: 'tt-wie-pill tt-wie-pill-accent' }
        : { label: fill(tr('Local: {model}'), { model: clipText(model, 40) }), className: 'tt-wie-pill tt-wie-pill-info' };
}

function resolveLlmRouteSource(status: WorldCompilerStatus): WorldCompilerLlmRouteSource {
    return status.llmRouteSource ?? (status.remoteApiConfigured ? 'secondary_api' : 'unavailable');
}

function llmRouteBadge(
    status: WorldCompilerStatus,
    routeSource: WorldCompilerLlmRouteSource,
    tr: Translate,
): { label: string; className: string; title?: string } {
    const rawLabel = status.llmRouteLabel?.trim() ?? '';
    const className = ROUTE_PILL_CLASS[routeSource];
    if (rawLabel) {
        return { label: fill(tr('LLM route: {label}'), { label: clipText(rawLabel, 44) }), className, title: rawLabel };
    }
    switch (routeSource) {
        case 'secondary_api': return { label: tr('LLM route: Secondary API'), className };
        case 'chat_fallback': return { label: tr('LLM route: Main chat'), className };
        case 'invalid_secondary_api': return { label: tr('Invalid secondary API'), className };
        case 'unavailable': return { label: tr('LLM unavailable'), className };
    }
}

function formatActiveCompileJob(job: ActiveCompileJob, tr: Translate): string {
    switch (job.kind) {
        case 'local': return fill(tr('Compiling "{book}"…'), { book: job.bookName });
        case 'llm': return fill(tr('Upgrading "{book}" with LLM…'), { book: job.bookName });
        case 'force': return fill(tr('Rebuilding "{book}" locally…'), { book: job.bookName });
    }
}

function formatCompiledTime(timestampMs: number): string {
    if (!Number.isFinite(timestampMs) || timestampMs <= 0) return '';
    try { return new Date(timestampMs).toLocaleString(); } catch { return ''; }
}

export function CompilerTab({
    activeBooks,
    engine,
    actions,
    tr,
    activeCompileJob,
    compileFeedback,
    compileError,
    compileDiagnostics,
    compilerRefreshTick,
    onCompileBook,
    onRequestRefresh,
}: CompilerTabProps) {
    const getCompilerStatus = engine.getCompilerStatus;
    const compileBook = engine.compileBook;

    const [scope, setScope] = useState<CompilerScope>(() => (
        activeBooks.length > 0 ? 'active' : 'all'
    ));
    const [loaded, setLoaded] = useState<LoadedCompilerStatus | null>(null);

    const statusEpochRef = useRef(0);

    const activeBooksKey = activeBooks.join('\u0000');
    const requestKey = `${scope}:${compilerRefreshTick}:${activeBooksKey}`;

    useEffect(() => {
        if (!getCompilerStatus) {
            return;
        }
        const epoch = ++statusEpochRef.current;
        const requestedBooks = scope === 'active' && activeBooks.length > 0
            ? [...activeBooks]
            : undefined;

        void getCompilerStatus(requestedBooks).then(
            (nextStatus) => {
                if (epoch !== statusEpochRef.current) return;
                setLoaded({ scope, activeBooksKey, requestKey, status: nextStatus, error: '' });
            },
            (reason: unknown) => {
                if (epoch !== statusEpochRef.current) return;
                setLoaded({
                    scope,
                    activeBooksKey,
                    requestKey,
                    status: null,
                    error: actions.errorText(reason) || tr('Failed to load compiler status.'),
                });
            },
        );

        return () => {
            statusEpochRef.current += 1;
        };
    }, [actions, activeBooks, activeBooksKey, getCompilerStatus, requestKey, scope, tr]);

    const scopeMatches = loaded !== null
        && loaded.scope === scope
        && (scope === 'all' || loaded.activeBooksKey === activeBooksKey);
    const loadError = scopeMatches ? loaded.error : '';
    const status = scopeMatches && !loadError ? loaded.status : null;
    const loading = Boolean(getCompilerStatus) && loaded?.requestKey !== requestKey;

    const visibleBooks = useMemo<WorldCompilerBookStatus[]>(() => {
        if (!status) {
            return [];
        }
        if (scope === 'active' && activeBooks.length === 0) {
            return [];
        }
        return status.books;
    }, [activeBooks.length, scope, status]);

    if (!getCompilerStatus) {
        return (
            <section className="tt-wie-section" aria-label={tr('Compiler')}>
                <div className="tt-wie-empty-card">
                    <i className="fa-solid fa-microchip" aria-hidden="true" />
                    <p>{tr('World Compiler API is unavailable in this host build.')}</p>
                </div>
            </section>
        );
    }

    const modeInfo = status ? modeBadge(status.mode, tr) : null;
    const embeddingInfo = status ? embeddingBadge(status, tr) : null;
    const routeSource = status ? resolveLlmRouteSource(status) : null;
    const routeInfo = status && routeSource ? llmRouteBadge(status, routeSource, tr) : null;
    const gov = status?.backgroundGovernance ?? null;
    const llmUpgradeAllowed = routeSource === 'secondary_api' || routeSource === 'chat_fallback';
    const llmUpgradeBlocked = !llmUpgradeAllowed;
    const llmUpgradeHint = routeSource === 'invalid_secondary_api'
        ? tr('Fix the secondary API configuration to enable LLM Upgrade.')
        : routeSource === 'unavailable'
            ? tr('Configure a secondary API or main chat connection to enable LLM Upgrade.')
            : undefined;

    return (
        <section className="tt-wie-section" aria-label={tr('Compiler')}>
            <div className="tt-wie-card tt-wie-summary-card">
                <div className="tt-wie-card-header">
                    <div className="tt-wie-card-title-group">
                        <h3 className="tt-wie-card-title">{tr('World Compiler Status')}</h3>
                        {modeInfo && (
                            <span className={modeInfo.className}>{modeInfo.label}</span>
                        )}
                        {routeInfo && (
                            <span className={routeInfo.className} title={routeInfo.title}>
                                {routeInfo.label}
                            </span>
                        )}
                        {embeddingInfo && (
                            <span
                                className={embeddingInfo.className}
                                title={status?.embeddingModel ?? undefined}
                            >
                                {embeddingInfo.label}
                            </span>
                        )}
                    </div>
                    <div className="tt-wie-actions">
                        <button
                            type="button"
                            className="menu_button menu_button_icon tt-wie-btn"
                            disabled={loading || activeCompileJob !== null}
                            onClick={onRequestRefresh}
                        >
                            <i className="fa-solid fa-arrows-rotate" aria-hidden="true" />
                            <span>{loading ? tr('Refreshing…') : tr('Refresh')}</span>
                        </button>
                    </div>
                </div>

                {gov && (
                    <div className="tt-wie-kpi-grid">
                        <div className="tt-wie-kpi">
                            <span className="tt-wie-kpi-value">
                                {gov.windowCallsUsed} / {gov.windowCallsLimit}
                            </span>
                            <span className="tt-wie-kpi-label">{tr('Window calls')}</span>
                        </div>
                        <div className="tt-wie-kpi">
                            <span className="tt-wie-kpi-value">
                                {formatCompactTokens(gov.windowTokensUsed)} / {formatCompactTokens(gov.windowTokensLimit)}
                            </span>
                            <span className="tt-wie-kpi-label">{tr('Window tokens')}</span>
                        </div>
                        <div className="tt-wie-kpi">
                            <span className="tt-wie-kpi-value">{gov.totalDeferredBudgetEntries}</span>
                            <span className="tt-wie-kpi-label">{tr('Deferred')}</span>
                        </div>
                        <div className="tt-wie-kpi">
                            <span className="tt-wie-kpi-value">{gov.activeQuarantinedEntries}</span>
                            <span className="tt-wie-kpi-label">{tr('Quarantined')}</span>
                        </div>
                    </div>
                )}

                <div className="tt-wie-bar">
                    <div className="tt-wie-segments" role="group" aria-label={tr('Compiler scope')}>
                        <button
                            type="button"
                            className="tt-wie-segment"
                            aria-pressed={scope === 'active'}
                            onClick={() => setScope('active')}
                        >
                            {fill(tr('Active books ({count})'), { count: activeBooks.length })}
                        </button>
                        <button
                            type="button"
                            className="tt-wie-segment"
                            aria-pressed={scope === 'all'}
                            onClick={() => setScope('all')}
                        >
                            {tr('All books')}
                        </button>
                    </div>
                    {status && (
                        <div className="tt-wie-pill-row tt-wie-bar-end">
                            <span className="tt-wie-pill tt-wie-pill-muted">
                                {fill(tr('Offline LLM: {state}'), {
                                    state: status.offlineLlmCompileEnabled ? tr('On') : tr('Off'),
                                })}
                            </span>
                            <span className="tt-wie-pill tt-wie-pill-muted">
                                {fill(tr('Auto Vector: {state}'), {
                                    state: status.autoVectorIndexEnabled ? tr('On') : tr('Off'),
                                })}
                            </span>
                        </div>
                    )}
                </div>
            </div>

            {routeSource === 'chat_fallback' && (
                <output className="tt-wie-banner tt-wie-banner-warning" aria-live="polite">
                    {tr('Manual LLM Upgrade will use the main chat connection and may issue multiple LLM calls (not capped by background budget).')}
                </output>
            )}
            {loadError && (
                <output className="tt-wie-banner tt-wie-banner-error" role="alert">
                    {loadError}
                </output>
            )}
            {activeCompileJob && (
                <output className="tt-wie-banner tt-wie-banner-status" aria-live="polite">
                    {formatActiveCompileJob(activeCompileJob, tr)}
                </output>
            )}
            {compileFeedback && (
                <output className="tt-wie-banner tt-wie-banner-status" aria-live="polite">
                    {compileFeedback}
                </output>
            )}
            {compileDiagnostics.length > 0 && (
                <output className="tt-wie-banner tt-wie-banner-warning" aria-live="polite">
                    {fill(tr('Diagnostics: {details}'), {
                        details: clipText(compileDiagnostics.join(' · '), 240),
                    })}
                </output>
            )}
            {compileError && (
                <output className="tt-wie-banner tt-wie-banner-error" role="alert">
                    {compileError}
                </output>
            )}

            {loading && !status ? (
                <div className="tt-wie-empty-card">
                    <i className="fa-solid fa-microchip" aria-hidden="true" />
                    <p>{tr('Loading compiler status…')}</p>
                </div>
            ) : loadError ? null : visibleBooks.length === 0 ? (
                <div className="tt-wie-empty-card">
                    <i className="fa-solid fa-book-open" aria-hidden="true" />
                    <p>
                        {scope === 'active'
                            ? tr('No active global worldbooks. Switch to All books to inspect all worldbooks.')
                            : tr('No worldbooks found for compilation.')}
                    </p>
                </div>
            ) : (
                <div className="tt-wie-compiler-book-list">
                    {visibleBooks.map((book) => {
                        const role = book.bookRole.trim();
                        const compiledTime = formatCompiledTime(book.lastCompiledAtMs);
                        const isBookCompiling = activeCompileJob?.bookName === book.bookName;
                        const busy = activeCompileJob !== null || !compileBook;
                        const forceRebuildNotice = book.llmCompiledEntries > 0
                            ? tr('Force Local Rebuild rebuilds local IR and clears existing LLM semantic summaries for this book.')
                            : undefined;

                        return (
                            <article
                                key={book.bookName}
                                className="tt-wie-card tt-wie-compiler-book-card"
                            >
                                <div className="tt-wie-card-header">
                                    <div className="tt-wie-card-title-group">
                                        <h4 className="tt-wie-card-title" title={book.bookName}>
                                            {clipText(book.bookName, 64)}
                                        </h4>
                                        {role && (
                                            <span className="tt-wie-pill tt-wie-pill-accent">{role}</span>
                                        )}
                                    </div>
                                    <span className="tt-wie-pill tt-wie-pill-muted">
                                        {fill(tr('{total} entries ({enabled} enabled)'), {
                                            total: book.totalEntries,
                                            enabled: book.enabledEntries,
                                        })}
                                    </span>
                                </div>

                                <div className="tt-wie-pill-row">
                                    <span className={`tt-wie-pill${book.llmCompiledEntries > 0 ? ' tt-wie-pill-accent' : ' tt-wie-pill-muted'}`}>
                                        {fill(tr('LLM: {count}'), { count: book.llmCompiledEntries })}
                                    </span>
                                    <span className={`tt-wie-pill${book.localCompiledEntries > 0 ? ' tt-wie-pill-info' : ' tt-wie-pill-muted'}`}>
                                        {fill(tr('Local: {count}'), { count: book.localCompiledEntries })}
                                    </span>
                                    <span className={`tt-wie-pill${book.uncompiledEntries > 0 ? ' tt-wie-pill-warning' : ' tt-wie-pill-muted'}`}>
                                        {fill(tr('Uncompiled: {count}'), { count: book.uncompiledEntries })}
                                    </span>
                                    <span className="tt-wie-pill">
                                        {fill(tr('Vectors: {vectorized} / {units}'), {
                                            vectorized: book.vectorizedUnits,
                                            units: book.vectorEligibleUnits ?? book.compiledUnits,
                                        })}
                                    </span>
                                    {compiledTime && (
                                        <span className="tt-wie-muted-text">
                                            {fill(tr('Last compiled: {time}'), { time: compiledTime })}
                                        </span>
                                    )}
                                </div>

                                <div className="tt-wie-actions tt-wie-compiler-book-actions">
                                    <button
                                        type="button"
                                        className="menu_button menu_button_icon tt-wie-btn tt-wie-btn-primary"
                                        disabled={busy}
                                        onClick={() => onCompileBook(book.bookName, 'local')}
                                    >
                                        <i className="fa-solid fa-gears" aria-hidden="true" />
                                        <span>
                                            {isBookCompiling && activeCompileJob?.kind === 'local'
                                                ? tr('Compiling…')
                                                : tr('Compile & Sync')}
                                        </span>
                                    </button>
                                    <button
                                        type="button"
                                        className="menu_button menu_button_icon tt-wie-btn"
                                        disabled={busy || llmUpgradeBlocked}
                                        title={llmUpgradeHint}
                                        onClick={() => onCompileBook(book.bookName, 'llm')}
                                    >
                                        <i className="fa-solid fa-wand-magic-sparkles" aria-hidden="true" />
                                        <span>
                                            {isBookCompiling && activeCompileJob?.kind === 'llm'
                                                ? tr('Upgrading…')
                                                : tr('LLM Upgrade')}
                                        </span>
                                    </button>
                                    <button
                                        type="button"
                                        className="menu_button menu_button_icon tt-wie-btn"
                                        disabled={busy}
                                        title={forceRebuildNotice}
                                        onClick={() => onCompileBook(book.bookName, 'force')}
                                    >
                                        <i className="fa-solid fa-rotate" aria-hidden="true" />
                                        <span>
                                            {isBookCompiling && activeCompileJob?.kind === 'force'
                                                ? tr('Rebuilding…')
                                                : tr('Force Local Rebuild')}
                                        </span>
                                    </button>
                                </div>
                                {forceRebuildNotice && (
                                    <p className="tt-wie-muted-text">{forceRebuildNotice}</p>
                                )}
                            </article>
                        );
                    })}
                </div>
            )}
        </section>
    );
}
