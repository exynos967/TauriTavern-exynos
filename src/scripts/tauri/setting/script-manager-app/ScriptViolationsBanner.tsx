import type { ScopedScriptViolation } from './ScriptManagerContract';

export type ScriptViolationsBannerProps = {
    violations: readonly ScopedScriptViolation[];
    onClear: () => void;
    tr: (key: string) => string;
};

export function ScriptViolationsBanner({ violations, onClear, tr }: ScriptViolationsBannerProps) {
    if (violations.length === 0) {
        return null;
    }

    return (
        <section
            className="tt-sm-card tt-sm-violations"
            aria-label={tr('Runtime Sandbox Violations')}
        >
            <div className="tt-sm-card-header">
                <h3 className="tt-sm-card-title">
                    {tr('Runtime Sandbox Violations')} ({violations.length})
                </h3>
                <button
                    type="button"
                    className="menu_button tt-sm-btn"
                    onClick={onClear}
                >
                    {tr('Clear Violations')}
                </button>
            </div>
            <ul className="tt-sm-violation-list" role="alert">
                {violations.map((item, idx) => (
                    <li key={`${item.scriptKey}:${item.code}:${idx}`} className="tt-sm-violation-item">
                        <div className="tt-sm-violation-head">
                            <strong>{item.scriptName || item.scriptKey}</strong>
                            <span className="tt-sm-pill tt-sm-pill-danger">{item.code}</span>
                            {item.operation ? <span className="tt-sm-muted">{item.operation}</span> : null}
                        </div>
                        <div className="tt-sm-violation-message">{item.message}</div>
                    </li>
                ))}
            </ul>
        </section>
    );
}
