import { useEffect, useMemo, useRef, useState, type Dispatch, type SetStateAction } from 'react';

import { clipText, fill, formatTokenCount, mapWithConcurrency } from './format';
import {
    runWorldInfoHealthCheck,
    type HealthCheckBookInput,
    type HealthCheckReport,
    type HealthFindingSeverity,
} from './health-check';
import type {
    Translate,
    WorldInfoBook,
    WorldInfoEngineActions,
    WorldInfoEngineClient,
} from './WorldInfoEngineContract';

export type HealthCheckScope = 'single' | 'active';
export type HealthSeverityFilter = 'all' | HealthFindingSeverity;

export type HealthCheckPersistedState = {
    scope: HealthCheckScope;
    pickedBook: string;
    report: HealthCheckReport | null;
    failedBooks: string[];
    severityFilter: HealthSeverityFilter;
};

export type HealthCheckTabProps = {
    books: readonly WorldInfoBook[];
    booksLoaded: boolean;
    activeBooks: readonly string[];
    state: HealthCheckPersistedState;
    onStateChange: Dispatch<SetStateAction<HealthCheckPersistedState>>;
    engine: WorldInfoEngineClient;
    actions: WorldInfoEngineActions;
    tr: Translate;
    onInspectEntry: (book: string, uid: number | null) => void;
};

function scoreTone(score: number): 'good' | 'warn' | 'bad' {
    if (score >= 85) {
        return 'good';
    }
    if (score >= 60) {
        return 'warn';
    }
    return 'bad';
}

export function HealthCheckTab({
    books,
    booksLoaded,
    activeBooks,
    state,
    onStateChange,
    engine,
    actions,
    tr,
    onInspectEntry,
}: HealthCheckTabProps) {
    const [scanning, setScanning] = useState(false);
    const [error, setError] = useState('');
    const scanEpochRef = useRef(0);

    useEffect(() => () => {
        scanEpochRef.current += 1;
    }, []);

    const effectiveSingleBook = useMemo(() => {
        if (state.pickedBook && (!booksLoaded || books.some(book => book.name === state.pickedBook))) {
            return state.pickedBook;
        }
        return books[0]?.name ?? '';
    }, [books, booksLoaded, state.pickedBook]);

    const { scope, report, failedBooks, severityFilter } = state;
    const canRun = scope === 'single' ? Boolean(effectiveSingleBook) : activeBooks.length > 0;

    const runScan = async () => {
        const targetBooks = scope === 'single'
            ? (effectiveSingleBook ? [effectiveSingleBook] : [])
            : [...activeBooks];

        if (targetBooks.length === 0) {
            setError(
                scope === 'active'
                    ? tr('No active global worldbooks to audit.')
                    : tr('Please select a worldbook to audit.'),
            );
            return;
        }

        const epoch = ++scanEpochRef.current;
        setScanning(true);
        setError('');
        try {
            const outcomes = await mapWithConcurrency(
                targetBooks,
                4,
                async (book): Promise<HealthCheckBookInput> => ({
                    book,
                    entries: await engine.listEntries(book),
                }),
            );
            if (epoch !== scanEpochRef.current) {
                return;
            }
            const loaded: HealthCheckBookInput[] = [];
            const failed: string[] = [];
            let firstFailure: unknown = null;
            for (let index = 0; index < outcomes.length; index += 1) {
                const outcome = outcomes[index];
                const bookName = targetBooks[index];
                if (outcome?.status === 'fulfilled') {
                    loaded.push(outcome.value);
                } else {
                    if (bookName) failed.push(bookName);
                    if (firstFailure === null && outcome?.status === 'rejected') {
                        firstFailure = outcome.reason;
                    }
                }
            }
            if (loaded.length === 0) {
                const detail = firstFailure !== null ? actions.errorText(firstFailure) : '';
                setError(detail || tr('Health check failed.'));
                return;
            }
            onStateChange(prev => ({
                ...prev,
                report: runWorldInfoHealthCheck(loaded),
                failedBooks: failed,
                severityFilter: 'all',
            }));
        } finally {
            if (epoch === scanEpochRef.current) {
                setScanning(false);
            }
        }
    };

    const filteredFindings = useMemo(() => {
        if (!report) {
            return [];
        }
        if (severityFilter === 'all') {
            return report.findings;
        }
        return report.findings.filter(finding => finding.severity === severityFilter);
    }, [report, severityFilter]);

    const openInEditor = async (book: string, uid: number) => {
        try {
            await actions.openEntry({ world: book, uid });
        } catch (reason) {
            actions.reportError(reason);
        }
    };

    const severityLabel = (severity: HealthFindingSeverity): string => {
        switch (severity) {
            case 'error':
                return tr('Error');
            case 'warning':
                return tr('Warning');
            case 'info':
                return tr('Info');
        }
    };

    return (
        <section className="tt-wie-section" aria-label={tr('Health Check')}>
            <div className="tt-wie-card tt-wie-toolbar-card">
                <div className="tt-wie-bar">
                    <div className="tt-wie-segments" role="group" aria-label={tr('Audit scope')}>
                        <button
                            type="button"
                            className="tt-wie-segment"
                            aria-pressed={scope === 'single'}
                            onClick={() => onStateChange(prev => ({ ...prev, scope: 'single' }))}
                        >
                            {tr('Single book')}
                        </button>
                        <button
                            type="button"
                            className="tt-wie-segment"
                            aria-pressed={scope === 'active'}
                            onClick={() => onStateChange(prev => ({ ...prev, scope: 'active' }))}
                        >
                            {fill(tr('All active global books ({count})'), { count: activeBooks.length })}
                        </button>
                    </div>

                    {scope === 'single' && (
                        <select
                            className="text_pole tt-wie-select"
                            aria-label={tr('Worldbook to audit')}
                            value={effectiveSingleBook}
                            disabled={books.length === 0}
                            onChange={event => onStateChange(prev => ({ ...prev, pickedBook: event.target.value }))}
                        >
                            {books.length === 0 ? (
                                <option value="">{tr('No worldbooks available')}</option>
                            ) : (
                                books.map(book => (
                                    <option key={book.name} value={book.name}>
                                        {book.displayName || book.name}
                                    </option>
                                ))
                            )}
                        </select>
                    )}

                    <button
                        type="button"
                        className="menu_button menu_button_icon tt-wie-btn tt-wie-btn-primary tt-wie-bar-end"
                        disabled={scanning || !canRun}
                        onClick={() => void runScan()}
                    >
                        <i className="fa-solid fa-stethoscope" aria-hidden="true" />
                        <span>
                            {scanning
                                ? tr('Scanning…')
                                : report
                                    ? tr('Re-scan')
                                    : tr('Run check')}
                        </span>
                    </button>
                </div>
                <p className="tt-wie-muted-text">
                    {tr('Runs deterministic offline checks for constant bloat, unreachable entries, broken regexes, noisy triggers, duplicates, and stale L1 cards.')}
                </p>
            </div>

            {error && (
                <output className="tt-wie-banner tt-wie-banner-error" role="alert">
                    {error}
                </output>
            )}

            {failedBooks.length > 0 && (
                <output className="tt-wie-banner tt-wie-banner-warning" aria-live="polite">
                    {fill(
                        tr('Skipped {count} book(s) that could not be loaded: {books}'),
                        { count: failedBooks.length, books: failedBooks.join(', ') },
                    )}
                </output>
            )}

            {!report ? (
                <div className="tt-wie-empty-card">
                    <i className="fa-solid fa-heart-pulse" aria-hidden="true" />
                    <p>{tr('Select a scope and run the check to audit lorebook health.')}</p>
                </div>
            ) : (
                <>
                    <div className="tt-wie-card tt-wie-summary-card">
                        <div className="tt-wie-summary-top">
                            <div
                                className={`tt-wie-score-badge tt-wie-score-${scoreTone(report.summary.score)}`}
                                aria-label={fill(tr('Health score: {score} out of 100'), { score: report.summary.score })}
                            >
                                <span className="tt-wie-score-value">{report.summary.score}</span>
                                <span className="tt-wie-score-label">{tr('Health Score')}</span>
                            </div>

                            <div className="tt-wie-kpi-grid">
                                <div className="tt-wie-kpi">
                                    <span className="tt-wie-kpi-value">{report.summary.totalBooks}</span>
                                    <span className="tt-wie-kpi-label">{tr('Books')}</span>
                                </div>
                                <div className="tt-wie-kpi">
                                    <span className="tt-wie-kpi-value">
                                        {report.summary.enabledEntries} / {report.summary.totalEntries}
                                    </span>
                                    <span className="tt-wie-kpi-label">{tr('Enabled entries')}</span>
                                </div>
                                <div className="tt-wie-kpi">
                                    <span className="tt-wie-kpi-value">
                                        {formatTokenCount(report.summary.constantTokens)}
                                    </span>
                                    <span className="tt-wie-kpi-label">{tr('Constant tokens')}</span>
                                </div>
                                <div className="tt-wie-kpi">
                                    <span className="tt-wie-kpi-value">
                                        {formatTokenCount(report.summary.totalTokens)}
                                    </span>
                                    <span className="tt-wie-kpi-label">{tr('Total tokens')}</span>
                                </div>
                            </div>
                        </div>

                        <div className="tt-wie-filter-row" role="group" aria-label={tr('Filter findings by severity')}>
                            <button
                                type="button"
                                className="tt-wie-filter-pill"
                                aria-pressed={severityFilter === 'all'}
                                onClick={() => onStateChange(prev => ({ ...prev, severityFilter: 'all' }))}
                            >
                                {fill(tr('All ({count})'), { count: report.findings.length })}
                            </button>
                            <button
                                type="button"
                                className="tt-wie-filter-pill tt-wie-filter-error"
                                aria-pressed={severityFilter === 'error'}
                                onClick={() => onStateChange(prev => ({ ...prev, severityFilter: 'error' }))}
                            >
                                {fill(tr('Errors ({count})'), { count: report.summary.errorCount })}
                            </button>
                            <button
                                type="button"
                                className="tt-wie-filter-pill tt-wie-filter-warning"
                                aria-pressed={severityFilter === 'warning'}
                                onClick={() => onStateChange(prev => ({ ...prev, severityFilter: 'warning' }))}
                            >
                                {fill(tr('Warnings ({count})'), { count: report.summary.warningCount })}
                            </button>
                            <button
                                type="button"
                                className="tt-wie-filter-pill tt-wie-filter-info"
                                aria-pressed={severityFilter === 'info'}
                                onClick={() => onStateChange(prev => ({ ...prev, severityFilter: 'info' }))}
                            >
                                {fill(tr('Info ({count})'), { count: report.summary.infoCount })}
                            </button>
                        </div>
                    </div>

                    {report.findings.length === 0 ? (
                        <div className="tt-wie-empty-card tt-wie-empty-healthy">
                            <i className="fa-solid fa-circle-check" aria-hidden="true" />
                            <p>{tr('No issues detected — this lorebook looks healthy!')}</p>
                        </div>
                    ) : filteredFindings.length === 0 ? (
                        <div className="tt-wie-empty-card">
                            <p>{tr('No findings match the selected severity filter.')}</p>
                        </div>
                    ) : (
                        <div className="tt-wie-finding-list">
                            {filteredFindings.map((finding) => {
                                const findingUid = finding.uid;
                                return (
                                    <article
                                        key={finding.id}
                                        className={`tt-wie-card tt-wie-finding-card tt-wie-severity-${finding.severity}`}
                                    >
                                        <div className="tt-wie-finding-header">
                                            <span className={`tt-wie-pill tt-wie-pill-${finding.severity}`}>
                                                {severityLabel(finding.severity)}
                                            </span>
                                            <strong className="tt-wie-finding-title">{tr(finding.titleKey)}</strong>
                                            {finding.tokens !== undefined && (
                                                <span className="tt-wie-pill tt-wie-pill-muted">
                                                    {fill(tr('{tokens} tok'), { tokens: formatTokenCount(finding.tokens) })}
                                                </span>
                                            )}
                                        </div>

                                        <div className="tt-wie-finding-meta">
                                            <span className="tt-wie-pill">
                                                {finding.book ? clipText(finding.book, 40) : tr('All audited books')}
                                            </span>
                                            {findingUid !== null && (
                                                <span className="tt-wie-muted-text">
                                                    #{findingUid} · {clipText(finding.entryTitle, 64)}
                                                </span>
                                            )}
                                        </div>

                                        <p className="tt-wie-finding-detail">
                                            {fill(tr(finding.detailKey), finding.detailParams)}
                                        </p>
                                        <p className="tt-wie-finding-hint">{tr(finding.hintKey)}</p>

                                        {finding.book && (
                                            <div className="tt-wie-actions">
                                                <button
                                                    type="button"
                                                    className="menu_button menu_button_icon tt-wie-btn"
                                                    onClick={() => onInspectEntry(finding.book, findingUid)}
                                                >
                                                    <i className="fa-solid fa-magnifying-glass" aria-hidden="true" />
                                                    <span>
                                                        {findingUid !== null ? tr('Inspect entry') : tr('Inspect book')}
                                                    </span>
                                                </button>
                                                {findingUid !== null && (
                                                    <button
                                                        type="button"
                                                        className="menu_button menu_button_icon tt-wie-btn"
                                                        onClick={() => void openInEditor(finding.book, findingUid)}
                                                    >
                                                        <i className="fa-solid fa-pen-to-square" aria-hidden="true" />
                                                        <span>{tr('Open in editor')}</span>
                                                    </button>
                                                )}
                                            </div>
                                        )}
                                    </article>
                                );
                            })}
                        </div>
                    )}
                </>
            )}
        </section>
    );
}
