export function isPlainObject(value: unknown): value is Record<string, unknown> {
    return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}

export function requirePlainObject(value: unknown, label: string): Record<string, unknown> {
    if (!isPlainObject(value)) {
        throw new Error(`${label} must be an object`);
    }
    return value;
}
