import { clipText, fill } from './format';
import type { Translate, WorldInfoSearchHit } from './WorldInfoEngineContract';

export type WorldInfoSearchResultsProps = {
    hits: readonly WorldInfoSearchHit[];
    diagnostics: readonly string[];
    tr: Translate;
    onSelectHit: (hit: WorldInfoSearchHit) => void;
};

export function WorldInfoSearchResults({
    hits,
    diagnostics,
    tr,
    onSelectHit,
}: WorldInfoSearchResultsProps) {
    return (
        <details className="tt-wie-card tt-wie-disclosure" open>
            <summary className="tt-wie-disclosure-summary">
                <span>{fill(tr('Search results ({count})'), { count: hits.length })}</span>
            </summary>
            <div className="tt-wie-disclosure-body">
                {diagnostics.length > 0 && (
                    <p className="tt-wie-muted-text">{diagnostics.join(' · ')}</p>
                )}
                {hits.length === 0 ? (
                    <p className="tt-wie-muted-text">{tr('No matching entries found.')}</p>
                ) : (
                    <ul className="tt-wie-search-list" aria-label={tr('Search results')}>
                        {hits.map((hit) => (
                            <li key={hit.ref} className="tt-wie-search-hit-item">
                                <button
                                    type="button"
                                    className="tt-wie-search-hit-btn"
                                    onClick={() => onSelectHit(hit)}
                                >
                                    <span className="tt-wie-entry-title">
                                        {clipText(hit.comment || `#${hit.uid}`, 72)}
                                    </span>
                                    <span className="tt-wie-pill-row">
                                        <span className="tt-wie-pill">{hit.score.toFixed(2)}</span>
                                        {hit.sources.map(source => (
                                            <span key={source} className="tt-wie-pill tt-wie-pill-muted">
                                                {source}
                                            </span>
                                        ))}
                                    </span>
                                </button>
                            </li>
                        ))}
                    </ul>
                )}
            </div>
        </details>
    );
}
