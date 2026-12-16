// @ts-check

/**
 * @param {unknown} value
 * @returns {value is Record<string, any>}
 */
export function isPlainObject(value) {
    return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}

/**
 * @param {unknown} value
 * @param {string} label
 * @returns {Record<string, any>}
 */
export function requirePlainObject(value, label) {
    if (!isPlainObject(value)) throw new Error(`${label} must be an object`);
    return value;
}

/** @param {unknown} value @param {string} label */
export function requireNonEmptyString(value, label) {
    const text = String(value || '').trim();
    if (!text) throw new Error(`${label} is required`);
    return text;
}

/** @param {unknown} value */
export function requireRunId(value) {
    return requireNonEmptyString(value, 'runId');
}

/** @param {unknown} value */
export function normalizeOptionalString(value) {
    if (value == null || value === '') return undefined;
    const text = String(value).trim();
    return text || undefined;
}

/** @param {unknown} value */
export function normalizeGenerationType(value) {
    return String(value || 'normal').trim() || 'normal';
}

export const TERMINAL_EVENTS = new Set([
    'run_completed',
    'run_partial_success',
    'run_cancelled',
    'run_failed',
]);

/** @param {unknown} error */
export function reportAsyncError(error) {
    queueMicrotask(() => {
        throw error;
    });
}

/** @param {(command: string, args?: any) => Promise<any>} safeInvoke @param {string} command */
export function createActionHandle(safeInvoke, command) {
    /** @param {string} action @param {unknown} [dto] */
    return (action, dto) => safeInvoke(command, {
        request: dto === undefined ? { action } : { action, dto },
    });
}
