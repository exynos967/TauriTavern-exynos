import { yieldIfNeeded } from './util/main-thread-yield.js';

/**
 * Parses decorators and hashes entries without retaining an intermediate entry array,
 * yielding cooperatively so large multi-book scans do not starve user input.
 * Hash input and property order match the legacy two-map implementation.
 * @param {object[]} entries
 * @param {(content: string) => [string[], string]} parseDecorators
 * @param {(value: string) => number} getStringHash
 * @param {() => Promise<void>} [maybeYield=yieldIfNeeded]
 * @returns {Promise<object[]>}
 */
export async function prepareWorldInfoEntries(entries, parseDecorators, getStringHash, maybeYield = yieldIfNeeded) {
    const prepared = new Array(entries.length);
    for (let i = 0; i < entries.length; i += 1) {
        if ((i & 63) === 0) {
            await maybeYield();
        }
        const entry = entries[i];
        const [decorators, content] = parseDecorators(entry.content || '');
        const preparedEntry = { ...entry, decorators, content };
        preparedEntry.hash = getStringHash(JSON.stringify(preparedEntry));
        prepared[i] = preparedEntry;
    }
    return prepared;
}
