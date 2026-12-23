import type { Translate, WorldInfoEntry } from './WorldInfoEngineContract';

/** Interpolates `{key}` placeholders in a translated string. */
export function fill(pattern: string, params?: Readonly<Record<string, string | number>>): string {
    if (!params) {
        return pattern;
    }
    return pattern.replace(/\{([a-zA-Z0-9_]+)\}/g, (match, key: string) => (
        Object.hasOwn(params, key) ? String(params[key]) : match
    ));
}

/** Pre-truncates text before DOM insertion to avoid laying out long single lines. */
export function clipText(text: string, maxLength: number): string {
    const normalized = text.replace(/\s+/g, ' ').trim();
    if (normalized.length <= maxLength) {
        return normalized;
    }
    return `${normalized.slice(0, Math.max(1, maxLength - 1))}…`;
}

export function entryDisplayTitle(entry: Pick<WorldInfoEntry, 'comment' | 'l0Line' | 'uid'>): string {
    const comment = entry.comment.trim();
    if (comment) {
        return comment;
    }
    const l0 = entry.l0Line.trim();
    if (l0) {
        return l0;
    }
    return `#${entry.uid}`;
}

export function formatTokenCount(tokens: number): string {
    return Math.max(0, Math.round(tokens)).toLocaleString();
}

export function formatCompactTokens(tokens: number): string {
    const safe = Math.max(0, Math.round(tokens));
    return safe < 1000 ? String(safe) : `${(safe / 1000).toFixed(1)}k`;
}

export function countLines(text: string): number {
    if (text.length === 0) {
        return 0;
    }
    let count = 1;
    for (let index = 0; index < text.length; index += 1) {
        if (text.charCodeAt(index) === 10) {
            count += 1;
        }
    }
    return count;
}

export function formatEntryPosition(
    entry: Pick<WorldInfoEntry, 'position' | 'depth' | 'outletName'>,
    tr: Translate,
): string {
    switch (entry.position) {
        case 0:
            return tr('Before Char');
        case 1:
            return tr('After Char');
        case 2:
            return tr('AN Top');
        case 3:
            return tr('AN Bottom');
        case 4:
            return fill(tr('@Depth {depth}'), { depth: entry.depth });
        case 5:
            return tr('EM Top');
        case 6:
            return tr('EM Bottom');
        case 7: {
            const name = entry.outletName.trim();
            return name ? fill(tr('Outlet: {name}'), { name: clipText(name, 32) }) : tr('Outlet');
        }
        default:
            return fill(tr('Position {position}'), { position: entry.position });
    }
}

export function shortIdentifier(value: string, maxLength = 12): string {
    if (value.length <= maxLength) {
        return value;
    }
    return `${value.slice(0, maxLength)}…`;
}

export function prettyJson(value: unknown): string {
    return JSON.stringify(value, null, 2) ?? '';
}

export function compactJsonValue(value: unknown, maxLength = 120): string {
    if (typeof value === 'string') {
        return clipText(value, maxLength);
    }
    try {
        return clipText(JSON.stringify(value) ?? String(value), maxLength);
    } catch {
        return clipText(String(value), maxLength);
    }
}

export function bookSetsMatch(a: readonly string[], b: readonly string[]): boolean {
    const setA = new Set(a.map(item => item.trim()).filter(Boolean));
    const setB = new Set(b.map(item => item.trim()).filter(Boolean));
    if (setA.size !== setB.size) {
        return false;
    }
    for (const item of setA) {
        if (!setB.has(item)) {
            return false;
        }
    }
    return true;
}

let fallbackIdCounter = 0;

export function createLoadoutId(): string {
    if (typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function') {
        return crypto.randomUUID();
    }
    fallbackIdCounter += 1;
    return `loadout_${Date.now().toString(36)}_${fallbackIdCounter.toString(36)}`;
}

/** Runs async work across items with bounded concurrency, preserving input order and settled outcomes. */
export async function mapWithConcurrency<T, R>(
    items: readonly T[],
    concurrency: number,
    fn: (item: T, index: number) => Promise<R>,
): Promise<PromiseSettledResult<R>[]> {
    const results = new Array<PromiseSettledResult<R>>(items.length);
    if (items.length === 0) {
        return results;
    }
    const limit = Math.max(1, Math.min(Math.trunc(concurrency) || 1, items.length));
    const iterator = items.entries();

    const worker = async () => {
        for (const [index, item] of iterator) {
            const [outcome] = await Promise.allSettled([
                Promise.resolve().then(() => fn(item, index)),
            ]);
            if (outcome) {
                results[index] = outcome;
            }
        }
    };

    await Promise.allSettled(Array.from({ length: limit }, () => worker()));
    return results;
}
