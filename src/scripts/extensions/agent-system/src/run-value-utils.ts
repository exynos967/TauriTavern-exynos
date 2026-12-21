export function isPrimitive(value: unknown): value is string | number | boolean {
    return typeof value === 'string' || typeof value === 'number' || typeof value === 'boolean';
}

export function stringValue(value: unknown): string {
    return typeof value === 'string' ? value : '';
}

export function scalarText(value: unknown): string {
    return isPrimitive(value) ? String(value) : '';
}

export function optionalString(value: unknown): string {
    return typeof value === 'string' ? value.trim() : '';
}

export function firstString(...values: unknown[]): string {
    return values.map(stringValue).find(Boolean) ?? '';
}

export function normalizeStringArray(value: unknown): string[] {
    return Array.isArray(value)
        ? value.map(stringValue).map(item => item.trim()).filter(Boolean)
        : [];
}

export function normalizeGuidanceIds(payload: Readonly<Record<string, unknown>>): string[] {
    const ids = normalizeStringArray(payload.guidanceIds);
    const guidanceId = stringValue(payload.guidanceId).trim();
    return guidanceId ? [guidanceId, ...ids] : ids;
}

export function requireRunId(value: string): string {
    const runId = value.trim();
    if (!runId) {
        throw new Error('Agent run id is required.');
    }
    return runId;
}
