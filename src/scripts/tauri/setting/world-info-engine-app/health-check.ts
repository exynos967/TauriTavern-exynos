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
    | 'l1_stale'
    | 'compiler_large_blue_catalog'
    | 'compiler_ambiguous_short_key';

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
const CONSTANT_CATALOG_INFO_TOKENS = 450;
const CONSTANT_BOOK_WARNING_TOKENS = 2000;
const CONSTANT_TOTAL_ERROR_TOKENS = 4000;
const IGNORE_BUDGET_HEAVY_TOKENS = 600;

const RUST_REGEX_FLAGS_PATTERN = /^[imsug]*$/;
const SINGLE_ASCII_PATTERN = /^[\x20-\x7E]$/;
const SINGLE_CJK_PATTERN = /^[\u4E00-\u9FFF]$/u;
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

function collectAmbiguousSingleCjkKeys(keys: readonly string[]): string[] {
    const ambiguous: string[] = [];
    const seen = new Set<string>();
    for (const key of keys) {
        if (!SINGLE_CJK_PATTERN.test(key) || NOISY_STOPWORDS.has(key) || seen.has(key)) continue;
        seen.add(key);
        ambiguous.push(key);
    }
    return ambiguous;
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
    const add = (
        rule: HealthRuleId,
        severity: HealthFindingSeverity,
        titleKey: string,
        detailKey: string,
        detailParams: Record<string, string | number>,
        hintKey: string,
        tokens?: number,
    ) => {
        findings.push({
            id: `${rule}:${book}:${entry.uid}`,
            rule,
            severity,
            book,
            uid: entry.uid,
            entryTitle: title,
            titleKey,
            detailKey,
            detailParams,
            hintKey,
            ...(tokens !== undefined ? { tokens } : {}),
        });
    };

    // 1. Constant entry bloat
    if (entry.constant && entry.tokenCount > CONSTANT_ENTRY_WARNING_TOKENS) {
        add(
            'constant_entry_bloat',
            entry.tokenCount > CONSTANT_ENTRY_ERROR_TOKENS ? 'error' : 'warning',
            'Large constant entry',
            'Always-active entry consumes {tokens} tokens on every turn.',
            { tokens: entry.tokenCount },
            'Consider switching to keyword triggers, splitting into smaller entries, or trimming unused details to preserve context budget.',
            entry.tokenCount,
        );
    }

    // 3. Volatile constant
    if (entry.constant) {
        const match = VOLATILE_CONSTANT_PATTERN.exec(entry.content);
        if (match) {
            add(
                'volatile_constant',
                'info',
                'Dynamic macro or script in constant entry',
                'Contains volatile EJS or macros ({sample}). TauriTavern isolates it into EphemeralTail to protect KV cache.',
                { sample: clipText(match[0], 32) },
                'Keep static lore separate from dynamic or scripted blocks so static content stays cache-pinned.',
                entry.tokenCount,
            );
        }
    }

    // 4. Empty keys on enabled non-constant, non-vectorized, non-@@activate entry
    if (!entry.constant && !entry.vectorized && !hasActivateDecorator(entry) && primaryKeys.length === 0) {
        add(
            'empty_keys',
            'error',
            'No trigger keywords',
            'Enabled dynamic entry has no keywords and is not constant or vectorized, so it can never activate via keyword matching.',
            {},
            'Add at least one trigger keyword, enable Constant, or disable the entry.',
        );
    }

    // 5. Zero probability gating
    if (entry.useProbability && entry.probability <= 0) {
        add(
            'zero_probability',
            'warning',
            'Trigger probability is 0%',
            'Probability gating is enabled at {probability}%, so this entry will silently never activate.',
            { probability: entry.probability },
            'Raise the trigger probability above 0% or turn off probability gating.',
        );
    }

    // 6. Outlet missing name
    if (entry.position === 7 && !entry.outletName.trim()) {
        add(
            'outlet_missing_name',
            'error',
            'Outlet position missing outlet name',
            'Entry targets an Outlet slot but has an empty outlet name, so its content will not be injected.',
            {},
            'Specify a matching Outlet name or switch to another insertion position.',
        );
    }

    // 7. Invalid regex key
    const invalidRegexKeys = collectInvalidRegexKeys(activeKeys);
    if (invalidRegexKeys.length > 0) {
        add(
            'invalid_regex_key',
            'error',
            'Invalid regex keyword',
            'Keyword regex failed to compile: {pattern}',
            { pattern: clipText(invalidRegexKeys.join(', '), 80) },
            'Fix the regular expression syntax or flags so keyword matching can evaluate it.',
        );
    }

    // 8. Noisy short key / stopword without whole-word or selective secondary guard
    const hasSecondaryGuard = entry.selective && secondaryKeys.length > 0;
    if (!entry.constant && entry.matchWholeWords !== true && !hasSecondaryGuard) {
        const noisyKeys = collectNoisyShortKeys(primaryKeys);
        if (noisyKeys.length > 0) {
            add(
                'noisy_short_key',
                'warning',
                'Overly broad short keyword',
                'Keyword {keys} matches too broadly without whole-word matching or secondary key filtering.',
                { keys: clipText(noisyKeys.map(key => `"${key}"`).join(', '), 64) },
                'Use a more specific keyword, enable Match Whole Words, or pair with Selective secondary keywords.',
            );
        }
    }

    // 10. Heavy entry ignoring budget
    if (entry.ignoreBudget && entry.tokenCount > IGNORE_BUDGET_HEAVY_TOKENS) {
        add(
            'ignore_budget_heavy',
            'warning',
            'Heavy entry ignores token budget',
            'Entry bypasses World Info token budget while consuming {tokens} tokens.',
            { tokens: entry.tokenCount },
            'Disable Ignore Budget or trim the entry so it cannot crowd out chat history.',
            entry.tokenCount,
        );
    }

    // 11. Stale L1 summary card
    if (isEntryL1Stale(entry)) {
        add(
            'l1_stale',
            'info',
            'L1 summary card is stale',
            'Original content changed after the L1 summary card was generated ({tokens} tokens).',
            { tokens: entry.tokenCount },
            'Inspect the entry to review and save an updated L1 summary for Agent mode.',
            entry.tokenCount,
        );
    }

    // 12. Compiler: large constant entry candidate for dynamic catalog
    if (entry.constant && entry.tokenCount > CONSTANT_CATALOG_INFO_TOKENS) {
        add(
            'compiler_large_blue_catalog',
            'info',
            'Large constant entry is a compiler catalog candidate',
            'Always-active entry ({tokens} tokens) exceeds 450 tokens. When World Compiler Agent mode is active, large non-mandatory constant lore (excluding contract or skill blocks) may move into the on-demand catalog instead of staying pinned.',
            { tokens: entry.tokenCount },
            'In Legacy mode it may keep occupying fixed prompt budget; in Compiler mode injection depends on entry role and turn relevance. Keep core rules under 450 tokens if you want them pinned unconditionally.',
            entry.tokenCount,
        );
    }

    // 13. Compiler: single-CJK-character key quarantined without positive secondary guard
    if (!entry.constant && !(hasSecondaryGuard && (entry.selectiveLogic === 'AndAny' || entry.selectiveLogic === 'AndAll'))) {
        const cjkKeys = collectAmbiguousSingleCjkKeys(primaryKeys);
        if (cjkKeys.length > 0) {
            add(
                'compiler_ambiguous_short_key',
                'info',
                'Single-character CJK trigger quarantined by compiler',
                'Single-character CJK keyword {keys} is quarantined in World Compiler mode and requires semantic corroboration or Agent disambiguation to activate.',
                { keys: clipText(cjkKeys.map(key => `"${key}"`).join(', '), 64) },
                'Use a multi-character phrase or pair with Selective AND secondary keywords (AndAny / AndAll) for deterministic triggering.',
            );
        }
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
    if (severityDelta !== 0) return severityDelta;
    const bookDelta = a.book.localeCompare(b.book);
    if (bookDelta !== 0) return bookDelta;
    const uidDelta = (a.uid ?? -1) - (b.uid ?? -1);
    return uidDelta !== 0 ? uidDelta : a.rule.localeCompare(b.rule);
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
            if (entry.disabled) continue;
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

    inspectDuplicates(enabledRefs, findings);
    findings.sort(compareFindings);

    let errorCount = 0;
    let warningCount = 0;
    let infoCount = 0;
    for (const finding of findings) {
        if (finding.severity === 'error') errorCount += 1;
        else if (finding.severity === 'warning') warningCount += 1;
        else infoCount += 1;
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
