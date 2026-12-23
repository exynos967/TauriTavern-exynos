import { useMemo, useState } from 'react';

import type {
    Translate,
    WorldInfoEntryRef,
    WorldInfoRetrievalEntryTrace,
    WorldInfoRetrievalTrace,
} from './RequestInspectorContract';
import { Highlight } from './TextBlock';
import { fill, formatCount } from './format';
import { countMatches } from './search';
import {
    summarizeWorldInfoTrace,
    worldInfoDropReasonLabel,
    worldInfoEntrySearchText,
    worldInfoLevelLabel,
    worldInfoRecallSourceLabel,
    worldInfoScopeLabel,
    worldInfoStrategyLabel,
    worldInfoTierLabel,
} from './source-names';

type EntryFilter = 'all' | 'injected' | 'dropped' | 'volatile' | 'rollback';

type PoolSegment = {
    key: string;
    label: string;
    tokens: number;
};

const ENTRIES_PAGE = 80;

const VOLATILE_TOOLTIP = 'Volatile constants read dynamic state and were isolated into Ephemeral tail to keep the static prefix cacheable.';
const ROLLBACK_TOOLTIP = 'Template variable mutations from dropped entries were safely rolled back.';

function buildPoolSegments(trace: WorldInfoRetrievalTrace, tr: Translate): PoolSegment[] {
    const { pools } = trace;
    if (!pools) {
        return [];
    }
    return [
        { key: 'local-constant', label: tr('Local constant'), tokens: pools.localConstantTokens },
        { key: 'global-constant', label: tr('Global constant'), tokens: pools.globalConstantTokens },
        { key: 'volatile-constant', label: tr('Volatile constant'), tokens: pools.volatileConstantTokens },
        { key: 'local-dynamic', label: tr('Local dynamic'), tokens: pools.localDynamicTokens },
        { key: 'global-dynamic', label: tr('Global dynamic'), tokens: pools.globalDynamicTokens },
        { key: 'outlet', label: tr('Outlet'), tokens: pools.outletTokens },
    ].filter(segment => segment.tokens > 0);
}

function formatEntryScore(entry: WorldInfoRetrievalEntryTrace, tr: Translate): { text: string; title: string } | null {
    const hasFused = Number.isFinite(entry.fusedScore) && entry.fusedScore > 0;
    const hasRaw = Number.isFinite(entry.rawScore) && entry.rawScore > 0;
    if (hasFused && hasRaw && Math.abs(entry.fusedScore - entry.rawScore) >= 0.005) {
        return {
            text: `${fill(tr('Score {score}'), { score: entry.fusedScore.toFixed(2) })} (${fill(tr('raw {score}'), { score: entry.rawScore.toFixed(2) })})`,
            title: `fused=${entry.fusedScore.toFixed(4)} raw=${entry.rawScore.toFixed(4)}`,
        };
    }
    if (hasFused) {
        return {
            text: fill(tr('Score {score}'), { score: entry.fusedScore.toFixed(2) }),
            title: `fused=${entry.fusedScore.toFixed(4)}`,
        };
    }
    if (hasRaw) {
        return {
            text: fill(tr('raw {score}'), { score: entry.rawScore.toFixed(2) }),
            title: `raw=${entry.rawScore.toFixed(4)}`,
        };
    }
    return null;
}

function matchesFilter(entry: WorldInfoRetrievalEntryTrace, filter: EntryFilter): boolean {
    switch (filter) {
        case 'injected': return entry.injectedLevel !== 'dropped';
        case 'dropped': return entry.injectedLevel === 'dropped';
        case 'volatile': return Boolean(entry.volatileIsolated);
        case 'rollback': return Boolean(entry.ejsRolledBack);
        default: return true;
    }
}

function WorldInfoEntryItem({ entry, needle, onOpenWorldInfoEntry, tr }: {
    entry: WorldInfoRetrievalEntryTrace;
    needle: string;
    onOpenWorldInfoEntry: ((ref: WorldInfoEntryRef) => void) | null;
    tr: Translate;
}) {
    const refText = `${entry.book}#${entry.uid}`;
    const title = entry.comment || refText;
    const score = formatEntryScore(entry, tr);

    return (
        <li className="tt-ri-wi-entry" data-level={entry.injectedLevel}>
            <div className="tt-ri-wi-entry-head">
                <div className="tt-ri-wi-entry-title-group">
                    <span className="tt-ri-wi-entry-title">
                        <Highlight text={title} needle={needle} />
                    </span>
                    {entry.comment && (
                        <span className="tt-ri-wi-entry-ref">
                            <Highlight text={refText} needle={needle} />
                        </span>
                    )}
                </div>
                <div className="tt-ri-wi-entry-stats">
                    <span>{fill(tr('{count} tokens'), { count: formatCount(entry.tokens) })}</span>
                    {score && <span title={score.title}>{score.text}</span>}
                    {onOpenWorldInfoEntry && (
                        <button
                            type="button"
                            className="tt-ri-link tt-ri-wi-open"
                            onClick={() => onOpenWorldInfoEntry({ world: entry.book, uid: entry.uid })}
                        >
                            <i className="fa-solid fa-arrow-up-right-from-square" aria-hidden="true" />
                            {' '}
                            {tr('Open entry')}
                        </button>
                    )}
                </div>
            </div>
            <div className="tt-ri-wi-badges">
                <span className="tt-ri-wi-badge tt-ri-wi-badge-level" data-level={entry.injectedLevel}>
                    <Highlight text={worldInfoLevelLabel(entry.injectedLevel, tr)} needle={needle} />
                </span>
                {entry.scope && (
                    <span className="tt-ri-wi-badge">
                        <Highlight text={worldInfoScopeLabel(entry.scope, tr)} needle={needle} />
                    </span>
                )}
                {entry.tier && (
                    <span className="tt-ri-wi-badge">
                        <Highlight text={worldInfoTierLabel(entry.tier, tr)} needle={needle} />
                    </span>
                )}
                {(entry.sources ?? []).map(source => (
                    <span key={source} className="tt-ri-wi-badge">
                        <Highlight text={worldInfoRecallSourceLabel(source, tr)} needle={needle} />
                    </span>
                ))}
                {entry.volatileIsolated && (
                    <span className="tt-ri-wi-badge tt-ri-wi-badge-volatile" title={tr(VOLATILE_TOOLTIP)}>
                        <Highlight text={tr('KV isolated')} needle={needle} />
                    </span>
                )}
                {entry.ejsRolledBack && (
                    <span className="tt-ri-wi-badge tt-ri-wi-badge-rollback" title={tr(ROLLBACK_TOOLTIP)}>
                        <Highlight text={tr('EJS rolled back')} needle={needle} />
                    </span>
                )}
            </div>
            {entry.droppedReason && (
                <div className="tt-ri-wi-drop-reason">
                    <span>{tr('Drop reason')}:</span>
                    {' '}
                    <Highlight text={worldInfoDropReasonLabel(entry.droppedReason, tr)} needle={needle} />
                </div>
            )}
        </li>
    );
}

/**
 * Rich breakdown of Rust WorldInfo Engine v3 staged retrieval: budget pools,
 * KV-isolated volatile constants, EJS rollbacks, interactive entry filters,
 * and engine diagnostics.
 */
export function WorldInfoTracePanel({ trace, needle, onOpenWorldInfoEntry, tr }: {
    trace: WorldInfoRetrievalTrace;
    needle: string;
    onOpenWorldInfoEntry: ((ref: WorldInfoEntryRef) => void) | null;
    tr: Translate;
}) {
    const [filter, setFilter] = useState<EntryFilter>('all');
    const [limit, setLimit] = useState(ENTRIES_PAGE);

    const summary = useMemo(() => summarizeWorldInfoTrace(trace), [trace]);
    const poolSegments = useMemo(() => buildPoolSegments(trace, tr), [trace, tr]);
    const poolTotal = poolSegments.reduce((sum, segment) => sum + segment.tokens, 0);
    const barScale = Math.max(trace.effectiveTokenBudget, poolTotal, trace.usedTokens, 1);
    const utilizationPct = trace.effectiveTokenBudget > 0
        ? Math.round((trace.usedTokens / trace.effectiveTokenBudget) * 100)
        : null;

    const entries = useMemo(() => trace.entries ?? [], [trace.entries]);

    const filterCounts = useMemo(() => {
        let injected = 0;
        let dropped = 0;
        let volatile = 0;
        let rollback = 0;
        for (const entry of entries) {
            if (entry.injectedLevel === 'dropped') {
                dropped += 1;
            } else {
                injected += 1;
            }
            if (entry.volatileIsolated) {
                volatile += 1;
            }
            if (entry.ejsRolledBack) {
                rollback += 1;
            }
        }
        return { all: entries.length, injected, dropped, volatile, rollback };
    }, [entries]);

    const effectiveFilter: EntryFilter = (filter === 'volatile' && filterCounts.volatile === 0)
        || (filter === 'rollback' && filterCounts.rollback === 0)
        ? 'all'
        : filter;

    const visibleEntries = useMemo(() => entries.filter((entry) => {
        if (!matchesFilter(entry, effectiveFilter)) {
            return false;
        }
        return needle === '' || countMatches(worldInfoEntrySearchText(entry, tr), needle) > 0;
    }), [entries, effectiveFilter, needle, tr]);

    const diagnostics = trace.diagnostics ?? [];
    const diagnosticsMatched = needle !== '' && diagnostics.some(line => countMatches(line, needle) > 0);

    const metadata = [
        ...(trace.safetyCeiling != null && trace.safetyCeiling > 0
            ? [fill(tr('Safety ceiling {count}'), { count: formatCount(trace.safetyCeiling) })]
            : []),
        ...(trace.pools?.globalConstantCeiling != null
            ? [fill(tr('Global constant ceiling {count}'), { count: formatCount(trace.pools.globalConstantCeiling) })]
            : []),
        ...(trace.pools?.globalDynamicCap != null
            ? [fill(tr('Global dynamic cap {count}'), { count: formatCount(trace.pools.globalDynamicCap) })]
            : []),
    ];

    const barAriaParts = [
        ...poolSegments.map(segment => `${segment.label} ${formatCount(segment.tokens)}`),
        ...(poolSegments.length === 0 && trace.usedTokens > 0
            ? [fill(tr('{used} / {budget} tokens'), {
                used: formatCount(trace.usedTokens),
                budget: formatCount(trace.effectiveTokenBudget),
            })]
            : []),
        ...(trace.l0Tokens > 0 ? [`${tr('L0 catalog')} ${formatCount(trace.l0Tokens)}`] : []),
    ];
    const barAriaLabel = barAriaParts.length > 0
        ? `${tr('WorldInfo budget breakdown')}: ${barAriaParts.join(', ')}`
        : tr('WorldInfo budget breakdown');

    const filterOptions: { key: EntryFilter; label: string; count: number }[] = [
        { key: 'all', label: tr('All'), count: filterCounts.all },
        { key: 'injected', label: tr('Injected'), count: filterCounts.injected },
        { key: 'dropped', label: tr('Dropped'), count: filterCounts.dropped },
        ...(filterCounts.volatile > 0
            ? [{ key: 'volatile' as const, label: tr('KV isolated'), count: filterCounts.volatile }]
            : []),
        ...(filterCounts.rollback > 0
            ? [{ key: 'rollback' as const, label: tr('EJS rolled back'), count: filterCounts.rollback }]
            : []),
    ];

    const shownEntries = visibleEntries.slice(0, limit);
    const remaining = visibleEntries.length - shownEntries.length;

    return (
        <div className="tt-ri-wi">
            <section className="tt-ri-wi-card">
                <div className="tt-ri-wi-header">
                    <div className="tt-ri-wi-budget">
                        <span className="tt-ri-wi-budget-value">
                            {fill(tr('{used} / {budget} tokens'), {
                                used: formatCount(trace.usedTokens),
                                budget: formatCount(trace.effectiveTokenBudget),
                            })}
                        </span>
                        {utilizationPct !== null && (
                            <span
                                className="tt-ri-wi-budget-pct"
                                data-over={utilizationPct > 100 ? 'true' : undefined}
                            >
                                {utilizationPct}%
                            </span>
                        )}
                        {trace.strategy && (
                            <span className="tt-ri-wi-badge tt-ri-wi-badge-strategy">
                                <Highlight text={worldInfoStrategyLabel(trace.strategy, tr)} needle={needle} />
                            </span>
                        )}
                    </div>
                    {metadata.length > 0 && (
                        <div className="tt-ri-wi-meta">
                            {metadata.map(item => <span key={item}>{item}</span>)}
                        </div>
                    )}
                </div>

                {(poolSegments.length > 0 || trace.usedTokens > 0 || trace.effectiveTokenBudget > 0) && (
                    <div className="tt-ri-wi-bar" role="img" aria-label={barAriaLabel}>
                        {poolSegments.length > 0
                            ? poolSegments.map(segment => (
                                <span
                                    key={segment.key}
                                    className="tt-ri-wi-bar-seg"
                                    data-pool={segment.key}
                                    style={{ width: `${(segment.tokens / barScale) * 100}%` }}
                                    title={`${segment.label}: ${fill(tr('{count} tokens'), { count: formatCount(segment.tokens) })}`}
                                />
                            ))
                            : trace.usedTokens > 0 && (
                                <span
                                    className="tt-ri-wi-bar-seg"
                                    data-pool="used"
                                    style={{ width: `${(trace.usedTokens / barScale) * 100}%` }}
                                />
                            )}
                    </div>
                )}

                {(poolSegments.length > 0 || trace.l0Tokens > 0) && (
                    <div className="tt-ri-wi-legend">
                        {poolSegments.map(segment => (
                            <span key={segment.key} className="tt-ri-wi-legend-item">
                                <span className="tt-ri-wi-swatch" data-pool={segment.key} aria-hidden="true" />
                                <span>{segment.label}</span>
                                <span className="tt-ri-wi-legend-val">{formatCount(segment.tokens)}</span>
                            </span>
                        ))}
                        {trace.l0Tokens > 0 && (
                            <span className="tt-ri-wi-legend-item">
                                <span className="tt-ri-wi-swatch" data-pool="l0-catalog" aria-hidden="true" />
                                <span>{tr('L0 catalog')}</span>
                                <span className="tt-ri-wi-legend-val">{formatCount(trace.l0Tokens)}</span>
                            </span>
                        )}
                    </div>
                )}

                <div className="tt-ri-wi-metrics">
                    <span className="tt-ri-wi-metric" data-tone={summary.admittedCount > 0 ? 'success' : undefined}>
                        {fill(tr('{count} injected'), { count: formatCount(summary.admittedCount) })}
                    </span>
                    <span className="tt-ri-wi-metric" data-tone={summary.droppedCount > 0 ? 'danger' : undefined}>
                        {fill(tr('{count} dropped'), { count: formatCount(summary.droppedCount) })}
                    </span>
                    {summary.volatileCount > 0 && (
                        <span className="tt-ri-wi-metric" data-tone="warning" title={tr(VOLATILE_TOOLTIP)}>
                            {fill(tr('{count} KV isolated'), { count: formatCount(summary.volatileCount) })}
                        </span>
                    )}
                    {summary.ejsRollbackCount > 0 && (
                        <span className="tt-ri-wi-metric" data-tone="danger" title={tr(ROLLBACK_TOOLTIP)}>
                            {fill(tr('{count} EJS rolled back'), { count: formatCount(summary.ejsRollbackCount) })}
                        </span>
                    )}
                </div>
            </section>

            {entries.length > 0 && (
                <>
                    <div className="tt-ri-wi-filters" role="group" aria-label={tr('Filter WorldInfo entries')}>
                        {filterOptions.map(option => (
                            <button
                                key={option.key}
                                type="button"
                                className="tt-ri-wi-filter"
                                aria-pressed={effectiveFilter === option.key}
                                onClick={() => setFilter(option.key)}
                            >
                                {`${option.label} (${formatCount(option.count)})`}
                            </button>
                        ))}
                    </div>

                    {shownEntries.length > 0 ? (
                        <ul className="tt-ri-wi-entries">
                            {shownEntries.map((entry, index) => (
                                <WorldInfoEntryItem
                                    key={`${entry.book}#${entry.uid}:${index}`}
                                    entry={entry}
                                    needle={needle}
                                    onOpenWorldInfoEntry={onOpenWorldInfoEntry}
                                    tr={tr}
                                />
                            ))}
                        </ul>
                    ) : (
                        <p className="tt-ri-dim">{tr('No matching WorldInfo entries')}</p>
                    )}

                    {remaining > 0 && (
                        <button type="button" className="tt-ri-link" onClick={() => setLimit(limit + ENTRIES_PAGE)}>
                            {fill(tr('Show {count} more'), { count: formatCount(remaining) })}
                        </button>
                    )}
                </>
            )}

            {diagnostics.length > 0 && (
                <details className="tt-ri-notice tt-ri-wi-diagnostics" open={diagnosticsMatched}>
                    <summary>{fill(tr('Engine diagnostics ({count})'), { count: diagnostics.length })}</summary>
                    <ul>
                        {diagnostics.map((line, index) => (
                            <li key={index}><Highlight text={line} needle={needle} /></li>
                        ))}
                    </ul>
                </details>
            )}
        </div>
    );
}
