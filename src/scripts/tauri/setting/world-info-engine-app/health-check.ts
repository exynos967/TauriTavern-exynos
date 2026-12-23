import { clipText, entryDisplayTitle } from './format';
import { isEntryL1Stale, type WorldInfoEntry } from './WorldInfoEngineContract';

export type HealthFindingSeverity = 'error' | 'warning' | 'info';

export type HealthRuleId =
    | 'constant_entry_bloat'
    | 'constant_pool_bloat'
    | 'volatile_constant'
    | 'empty_keys'
    | 'zero_probability'
    | 'outlet_missing_name'
    | 'invalid_regex_key'
    | 'noisy_short_key'
    | 'duplicate_content_or_keys'
    | 'ignore_budget_heavy'
    | 'l1_stale';

export type HealthCheckBookInput = {
    book: string;
    entries: readonly WorldInfoEntry[];
};

export type HealthFinding = {
    id: string;
    rule: HealthRuleId;
    severity: HealthFindingSeverity;
    book: string;
    uid: number | null;
    entryTitle: string;
    titleKey: string;
    detailKey: string;
    detailParams: Record<string, string | number>;
    hintKey: string;
    tokens?: number;
};

export type HealthCheckSummary = {
    totalBooks: number;
    totalEntries: number;
    enabledEntries: number;
    constantEntries: number;
    constantTokens: number;
    totalTokens: number;
    errorCount: number;
    warningCount: number;
    infoCount: number;
    score: number;
};

export type HealthCheckReport = {
    summary: HealthCheckSummary;
    findings: HealthFinding[];
};

const CONSTANT_ENTRY_WARNING_TOKENS = 800;
const CONSTANT_ENTRY_ERROR_TOKENS = 2000;
const CONSTANT_BOOK_WARNING_TOKENS = 2000;
const CONSTANT_TOTAL_ERROR_TOKENS = 4000;
const IGNORE_BUDGET_HEAVY_TOKENS = 600;

const RUST_REGEX_FLAGS_PATTERN = /^[imsug]*$/;
const SINGLE_ASCII_PATTERN = /^[\x20-\x7E]$/;
const VOLATILE_CONSTANT_PATTERN = /<%|\{\{\s*(?:pick|weekday|isotime|isodate|hasvar|hasglobalvar|outlet|lastmessage|lastusermessage|lastcharmessage|getvar|setvar|addvar|incvar|decvar|getglobalvar|setglobalvar|addglobalvar|incglobalvar|decglobalvar|get_chat(?:_variable)?|get_(?:global|preset|character|message)_variable|roll|random|time|date)(?=(?:::|:|\}\}|\s))[^}\n]{0,64}(?:\}\})?/i;

const NOISY_STOPWORDS = new Set(['the', 'and', 'for', 'you', 'are', '的', '了', '是', '我', '你']);
const SEVERITY_RANK: Record<HealthFindingSeverity, number> = { error: 0, warning: 1, info: 2 };

type BookEntryRef = { book: string; entry: WorldInfoEntry };

function trimmedNonEmpty(items: readonly string[]): string[] {
    return items.map(item => item.trim()).filter(Boolean);
}

/** Mirrors Rust `parse_js_regex_literal` in `tt-domain/src/models/world_info/matcher.rs`. */
function parseJsRegexLiteral(key: string): { pattern: string; flags: string } | null {
    if (!key.startsWith('/')) return null;
    const rest = key.slice(1);
    const lastSlash = rest.lastIndexOf('/');
    if (lastSlash <= 0) return null;
    const flags = rest.slice(lastSlash + 1);
    if (!RUST_REGEX_FLAGS_PATTERN.test(flags)) return null;
    return { pattern: rest.slice(0, lastSlash), flags };
}

function hasActivateDecorator(entry: WorldInfoEntry): boolean {
    return entry.decorators.some(decorator => decorator.trim().toLowerCase() === '@@activate');
}

function collectInvalidRegexKeys(keys: readonly string[]): string[] {
    const bad: string[] = [];
    for (const raw of keys) {
        const parsed = parseJsRegexLiteral(raw);
        if (!parsed) continue;
        try {
            new RegExp(parsed.pattern, [...new Set(parsed.flags)].join(''));
        } catch {
            bad.push(raw);
        }
    }
    return bad;
}

function collectNoisyShortKeys(keys: readonly string[]): string[] {
    const noisy: string[] = [];
    const seen = new Set<string>();
    for (const key of keys) {
        if (parseJsRegexLiteral(key) !== null) continue;
        const lower = key.toLowerCase();
        const isSingleAscii = key.length === 1 && SINGLE_ASCII_PATTERN.test(key);
        if ((isSingleAscii || NOISY_STOPWORDS.has(lower)) && !seen.has(lower)) {
            seen.add(lower);
            noisy.push(key);
        }
    }
    return noisy;
}

function inspectEntry(
    book: string,
    entry: WorldInfoEntry,
    findings: HealthFinding[],
): void {
    const title = entryDisplayTitle(entry);
    const primaryKeys = trimmedNonEmpty(entry.keys);
    const secondaryKeys = entry.selective ? trimmedNonEmpty(entry.secondaryKeys) : [];
    const activeKeys = [...primaryKeys, ...secondaryKeys];

    // 1. Constant entry bloat
    if (entry.constant && entry.tokenCount > CONSTANT_ENTRY_WARNING_TOKENS) {
        const severity: HealthFindingSeverity = entry.tokenCount > CONSTANT_ENTRY_ERROR_TOKENS
            ? 'error'
            : 'warning';
        findings.push({
            id: `constant_entry_bloat:${book}:${entry.uid}`,
            rule: 'constant_entry_bloat',
            severity,
            book,
            uid: entry.uid,
            entryTitle: title,
            titleKey: 'Large constant entry',
            detailKey: 'Always-active entry consumes {tokens} tokens on every turn.',
            detailParams: { tokens: entry.tokenCount },
            hintKey: 'Consider switching to keyword triggers, splitting into smaller entries, or trimming unused details to preserve context budget.',
            tokens: entry.tokenCount,
        });
    }

    // 3. Volatile constant
    if (entry.constant) {
        const match = VOLATILE_CONSTANT_PATTERN.exec(entry.content);
        if (match) {
            findings.push({
                id: `volatile_constant:${book}:${entry.uid}`,
                rule: 'volatile_constant',
                severity: 'info',
                book,
                uid: entry.uid,
                entryTitle: title,
                titleKey: 'Dynamic macro or script in constant entry',
                detailKey: 'Contains volatile EJS or macros ({sample}). TauriTavern isolates it into EphemeralTail to protect KV cache.',
                detailParams: { sample: clipText(match[0], 32) },
                hintKey: 'Keep static lore separate from dynamic or scripted blocks so static content stays cache-pinned.',
                tokens: entry.tokenCount,
            });
        }
    }

    // 4. Empty keys on enabled non-constant, non-vectorized, non-@@activate entry
    if (!entry.constant && !entry.vectorized && !hasActivateDecorator(entry) && primaryKeys.length === 0) {
        findings.push({
            id: `empty_keys:${book}:${entry.uid}`,
            rule: 'empty_keys',
            severity: 'error',
            book,
            uid: entry.uid,
            entryTitle: title,
            titleKey: 'No trigger keywords',
            detailKey: 'Enabled dynamic entry has no keywords and is not constant or vectorized, so it can never activate via keyword matching.',
            detailParams: {},
            hintKey: 'Add at least one trigger keyword, enable Constant, or disable the entry.',
        });
    }

    // 5. Zero probability gating
    if (entry.useProbability && entry.probability <= 0) {
        findings.push({
            id: `zero_probability:${book}:${entry.uid}`,
            rule: 'zero_probability',
            severity: 'warning',
            book,
            uid: entry.uid,
            entryTitle: title,
            titleKey: 'Trigger probability is 0%',
            detailKey: 'Probability gating is enabled at {probability}%, so this entry will silently never activate.',
            detailParams: { probability: entry.probability },
            hintKey: 'Raise the trigger probability above 0% or turn off probability gating.',
        });
    }

    // 6. Outlet missing name
    if (entry.position === 7 && !entry.outletName.trim()) {
        findings.push({
            id: `outlet_missing_name:${book}:${entry.uid}`,
            rule: 'outlet_missing_name',
            severity: 'error',
            book,
            uid: entry.uid,
            entryTitle: title,
            titleKey: 'Outlet position missing outlet name',
            detailKey: 'Entry targets an Outlet slot but has an empty outlet name, so its content will not be injected.',
            detailParams: {},
            hintKey: 'Specify a matching Outlet name or switch to another insertion position.',
        });
    }

    // 7. Invalid regex key
    const invalidRegexKeys = collectInvalidRegexKeys(activeKeys);
    if (invalidRegexKeys.length > 0) {
        findings.push({
            id: `invalid_regex_key:${book}:${entry.uid}`,
            rule: 'invalid_regex_key',
            severity: 'error',
            book,
            uid: entry.uid,
            entryTitle: title,
            titleKey: 'Invalid regex keyword',
            detailKey: 'Keyword regex failed to compile: {pattern}',
            detailParams: { pattern: clipText(invalidRegexKeys.join(', '), 80) },
            hintKey: 'Fix the regular expression syntax or flags so keyword matching can evaluate it.',
        });
    }

    // 8. Noisy short key / stopword without whole-word or selective secondary guard
    const hasSecondaryGuard = entry.selective && secondaryKeys.length > 0;
    if (!entry.constant && entry.matchWholeWords !== true && !hasSecondaryGuard) {
        const noisyKeys = collectNoisyShortKeys(primaryKeys);
        if (noisyKeys.length > 0) {
            findings.push({
                id: `noisy_short_key:${book}:${entry.uid}`,
                rule: 'noisy_short_key',
                severity: 'warning',
                book,
                uid: entry.uid,
                entryTitle: title,
                titleKey: 'Overly broad short keyword',
                detailKey: 'Keyword {keys} matches too broadly without whole-word matching or secondary key filtering.',
                detailParams: { keys: clipText(noisyKeys.map(key => `"${key}"`).join(', '), 64) },
                hintKey: 'Use a more specific keyword, enable Match Whole Words, or pair with Selective secondary keywords.',
            });
        }
    }

    // 10. Heavy entry ignoring budget
    if (entry.ignoreBudget && entry.tokenCount > IGNORE_BUDGET_HEAVY_TOKENS) {
        findings.push({
            id: `ignore_budget_heavy:${book}:${entry.uid}`,
            rule: 'ignore_budget_heavy',
            severity: 'warning',
            book,
            uid: entry.uid,
            entryTitle: title,
            titleKey: 'Heavy entry ignores token budget',
            detailKey: 'Entry bypasses World Info token budget while consuming {tokens} tokens.',
            detailParams: { tokens: entry.tokenCount },
            hintKey: 'Disable Ignore Budget or trim the entry so it cannot crowd out chat history.',
            tokens: entry.tokenCount,
        });
    }

    // 11. Stale L1 summary card
    if (isEntryL1Stale(entry)) {
        findings.push({
            id: `l1_stale:${book}:${entry.uid}`,
            rule: 'l1_stale',
            severity: 'info',
            book,
            uid: entry.uid,
            entryTitle: title,
            titleKey: 'L1 summary card is stale',
            detailKey: 'Original content changed after the L1 summary card was generated ({tokens} tokens).',
            detailParams: { tokens: entry.tokenCount },
            hintKey: 'Inspect the entry to review and save an updated L1 summary for Agent mode.',
            tokens: entry.tokenCount,
        });
    }
}

function inspectDuplicates(
    enabledRefs: readonly BookEntryRef[],
    findings: HealthFinding[],
): void {
    const byContentHash = new Map<string, BookEntryRef[]>();
    const byKeySignature = new Map<string, { keys: string[]; refs: BookEntryRef[] }>();

    for (const ref of enabledRefs) {
        const sha = ref.entry.contentSha256.trim();
        if (sha && ref.entry.content.trim().length > 0) {
            const list = byContentHash.get(sha);
            if (list) list.push(ref);
            else byContentHash.set(sha, [ref]);
        }

        if (!ref.entry.constant && !ref.entry.inclusionGroup.trim()) {
            const primaryKeys = trimmedNonEmpty(ref.entry.keys);
            if (primaryKeys.length > 0) {
                const normalized = [...new Set(primaryKeys.map(key => key.toLowerCase()))].sort();
                const signature = normalized.join('\u0000');
                const existing = byKeySignature.get(signature);
                if (existing) existing.refs.push(ref);
                else byKeySignature.set(signature, { keys: normalized, refs: [ref] });
            }
        }
    }

    for (const [sha, refs] of byContentHash) {
        const first = refs.length >= 2 ? refs[0] : undefined;
        if (!first) continue;
        const entriesPreview = clipText(
            refs.map(item => `${item.book}#${item.entry.uid}`).join(', '),
            120,
        );
        findings.push({
            id: `duplicate_content:${sha}`,
            rule: 'duplicate_content_or_keys',
            severity: 'warning',
            book: first.book,
            uid: first.entry.uid,
            entryTitle: entryDisplayTitle(first.entry),
            titleKey: 'Duplicate entry content',
            detailKey: '{count} enabled entries share identical content ({entries}).',
            detailParams: { count: refs.length, entries: entriesPreview },
            hintKey: 'Merge or disable redundant copies to save context tokens and avoid double injection.',
            tokens: first.entry.tokenCount,
        });
    }

    for (const [signature, group] of byKeySignature) {
        const first = group.refs.length >= 2 ? group.refs[0] : undefined;
        if (!first) continue;
        const keysPreview = clipText(group.keys.join(', '), 80);
        const entriesPreview = clipText(
            group.refs.map(item => `${item.book}#${item.entry.uid}`).join(', '),
            120,
        );
        findings.push({
            id: `duplicate_keys:${signature}`,
            rule: 'duplicate_content_or_keys',
            severity: 'info',
            book: first.book,
            uid: first.entry.uid,
            entryTitle: entryDisplayTitle(first.entry),
            titleKey: 'Duplicate trigger keywords',
            detailKey: '{count} enabled entries share identical keywords ({keys}) without an inclusion group ({entries}).',
            detailParams: {
                count: group.refs.length,
                keys: keysPreview,
                entries: entriesPreview,
            },
            hintKey: 'Assign a shared Inclusion Group if they should compete, or differentiate their keywords.',
        });
    }
}

function computeHealthScore(errorCount: number, warningCount: number, infoCount: number): number {
    const infoPenalty = Math.min(20, infoCount * 2);
    const raw = 100 - (errorCount * 15) - (warningCount * 6) - infoPenalty;
    return Math.max(0, Math.min(100, raw));
}

function compareFindings(a: HealthFinding, b: HealthFinding): number {
    const severityDelta = SEVERITY_RANK[a.severity] - SEVERITY_RANK[b.severity];
    if (severityDelta !== 0) {
        return severityDelta;
    }
    const bookDelta = a.book.localeCompare(b.book);
    if (bookDelta !== 0) {
        return bookDelta;
    }
    const uidA = a.uid ?? -1;
    const uidB = b.uid ?? -1;
    if (uidA !== uidB) {
        return uidA - uidB;
    }
    return a.rule.localeCompare(b.rule);
}

/** Runs deterministic offline diagnostics across one or more lorebooks. */
export function runWorldInfoHealthCheck(books: readonly HealthCheckBookInput[]): HealthCheckReport {
    const findings: HealthFinding[] = [];
    const enabledRefs: BookEntryRef[] = [];

    let totalEntries = 0;
    let enabledEntries = 0;
    let constantEntries = 0;
    let constantTokens = 0;
    let totalTokens = 0;

    for (const { book, entries } of books) {
        let bookConstantTokens = 0;
        for (const entry of entries) {
            totalEntries += 1;
            const tokens = Math.max(0, Number.isFinite(entry.tokenCount) ? entry.tokenCount : 0);
            totalTokens += tokens;
            if (entry.disabled) {
                continue;
            }
            enabledEntries += 1;
            enabledRefs.push({ book, entry });
            if (entry.constant) {
                constantEntries += 1;
                constantTokens += tokens;
                bookConstantTokens += tokens;
            }
            inspectEntry(book, entry, findings);
        }

        // 2a. Per-book constant pool bloat
        if (bookConstantTokens > CONSTANT_BOOK_WARNING_TOKENS) {
            const singleBookOverTotal = books.length === 1 && bookConstantTokens > CONSTANT_TOTAL_ERROR_TOKENS;
            findings.push({
                id: `constant_pool_bloat:${book}`,
                rule: 'constant_pool_bloat',
                severity: singleBookOverTotal ? 'error' : 'warning',
                book,
                uid: null,
                entryTitle: book,
                titleKey: singleBookOverTotal ? 'Constant token pool exceeds safe ceiling' : 'High constant token pool in book',
                detailKey: singleBookOverTotal
                    ? 'Always-active entries in {book} total {tokens} tokens (over 4,000).'
                    : 'Always-active entries in {book} total {tokens} tokens (over 2,000).',
                detailParams: { book, tokens: bookConstantTokens },
                hintKey: 'Move situational lore from Constant to keyword-triggered entries so constant tokens leave room for chat history.',
                tokens: bookConstantTokens,
            });
        }
    }

    // 2b. Cross-book constant pool bloat
    if (books.length > 1 && constantTokens > CONSTANT_TOTAL_ERROR_TOKENS) {
        findings.push({
            id: 'constant_pool_bloat:__total__',
            rule: 'constant_pool_bloat',
            severity: 'error',
            book: '',
            uid: null,
            entryTitle: '',
            titleKey: 'Combined constant token pool exceeds safe ceiling',
            detailKey: 'Always-active entries across {books} books total {tokens} tokens (over 4,000).',
            detailParams: { books: books.length, tokens: constantTokens },
            hintKey: 'Reduce active global books with a leaner Loadout or convert heavy constant entries to keyword triggers.',
            tokens: constantTokens,
        });
    }

    // 9. Duplicate content or primary keys
    inspectDuplicates(enabledRefs, findings);

    findings.sort(compareFindings);

    let errorCount = 0;
    let warningCount = 0;
    let infoCount = 0;
    for (const finding of findings) {
        if (finding.severity === 'error') {
            errorCount += 1;
        } else if (finding.severity === 'warning') {
            warningCount += 1;
        } else {
            infoCount += 1;
        }
    }

    return {
        summary: {
            totalBooks: books.length,
            totalEntries,
            enabledEntries,
            constantEntries,
            constantTokens,
            totalTokens,
            errorCount,
            warningCount,
            infoCount,
            score: computeHealthScore(errorCount, warningCount, infoCount),
        },
        findings,
    };
}
