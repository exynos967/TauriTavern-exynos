import { expect, test } from '@rstest/core';

import { runWorldInfoHealthCheck } from './health-check';
import { isEntryL1Stale, type WorldInfoEntry } from './WorldInfoEngineContract';

function makeEntry(overrides: Partial<WorldInfoEntry> = {}): WorldInfoEntry {
    return {
        id: 1,
        bookName: 'Lore',
        entryKey: 'Lore#1',
        uid: 1,
        displayOrder: 100,
        comment: 'Sample entry',
        content: 'Static lore content about the northern citadel.',
        contentSha256: 'sha-default-1',
        tokenCount: 180,
        l0Line: 'Northern citadel overview',
        l1Card: 'Northern citadel overview',
        l1Source: 'auto',
        l1ContentSha256: 'sha-default-1',
        disabled: false,
        constant: false,
        vectorized: false,
        selective: false,
        selectiveLogic: 'AndAny',
        keys: ['citadel'],
        keysText: 'citadel',
        secondaryKeys: [],
        position: 0,
        depth: 4,
        role: 0,
        outletName: '',
        probability: 100,
        useProbability: false,
        ignoreBudget: false,
        scanDepth: null,
        caseSensitive: null,
        matchWholeWords: null,
        excludeRecursion: false,
        preventRecursion: false,
        delayUntilRecursion: 0,
        sticky: null,
        cooldown: null,
        delay: null,
        inclusionGroup: '',
        groupOverride: false,
        groupWeight: 100,
        useGroupScoring: null,
        triggers: [],
        characterFilter: null,
        decorators: [],
        matchSourcesMask: 0,
        updatedAtMs: 1_700_000_000_000,
        ...overrides,
    };
}

test('healthy lorebook scores 100 and ignores disabled entries', () => {
    const report = runWorldInfoHealthCheck([
        {
            book: 'Clean',
            entries: [
                makeEntry({ uid: 1, contentSha256: 'a', l1ContentSha256: 'a', keys: ['citadel'] }),
                makeEntry({
                    uid: 2,
                    disabled: true,
                    constant: true,
                    tokenCount: 5000,
                    keys: [],
                    position: 7,
                    outletName: '',
                }),
            ],
        },
    ]);

    expect(report.summary.score).toBe(100);
    expect(report.summary.totalBooks).toBe(1);
    expect(report.summary.totalEntries).toBe(2);
    expect(report.summary.enabledEntries).toBe(1);
    expect(report.findings).toEqual([]);
});

test('constant entry bloat distinguishes warning (>800) and error (>2000)', () => {
    const report = runWorldInfoHealthCheck([
        {
            book: 'World',
            entries: [
                makeEntry({ uid: 1, constant: true, tokenCount: 800, contentSha256: 's1', l1ContentSha256: 's1' }),
                makeEntry({ uid: 2, constant: true, tokenCount: 801, contentSha256: 's2', l1ContentSha256: 's2' }),
                makeEntry({ uid: 3, constant: true, tokenCount: 2001, contentSha256: 's3', l1ContentSha256: 's3' }),
            ],
        },
    ]);

    const bloat = report.findings.filter(item => item.rule === 'constant_entry_bloat');
    expect(bloat).toHaveLength(2);
    expect(bloat.find(item => item.uid === 2)?.severity).toBe('warning');
    expect(bloat.find(item => item.uid === 3)?.severity).toBe('error');
});

test('constant pool bloat flags per-book (>2000 warning) and cross-book (>4000 error)', () => {
    const report = runWorldInfoHealthCheck([
        {
            book: 'BookA',
            entries: [
                makeEntry({ uid: 1, bookName: 'BookA', constant: true, tokenCount: 700, contentSha256: 'a1', l1ContentSha256: 'a1' }),
                makeEntry({ uid: 2, bookName: 'BookA', constant: true, tokenCount: 700, contentSha256: 'a2', l1ContentSha256: 'a2' }),
                makeEntry({ uid: 3, bookName: 'BookA', constant: true, tokenCount: 700, contentSha256: 'a3', l1ContentSha256: 'a3' }),
            ],
        },
        {
            book: 'BookB',
            entries: [
                makeEntry({ uid: 1, bookName: 'BookB', constant: true, tokenCount: 700, contentSha256: 'b1', l1ContentSha256: 'b1' }),
                makeEntry({ uid: 2, bookName: 'BookB', constant: true, tokenCount: 700, contentSha256: 'b2', l1ContentSha256: 'b2' }),
                makeEntry({ uid: 3, bookName: 'BookB', constant: true, tokenCount: 700, contentSha256: 'b3', l1ContentSha256: 'b3' }),
            ],
        },
    ]);

    const poolFindings = report.findings.filter(item => item.rule === 'constant_pool_bloat');
    expect(poolFindings).toHaveLength(3);
    expect(poolFindings.find(item => item.book === 'BookA')?.severity).toBe('warning');
    expect(poolFindings.find(item => item.book === 'BookB')?.severity).toBe('warning');
    expect(poolFindings.find(item => item.book === '')?.severity).toBe('error');
    expect(report.summary.constantTokens).toBe(4200);
});

test('volatile constant flags dynamic EJS and volatile macros with boundary anchoring', () => {
    const report = runWorldInfoHealthCheck([
        {
            book: 'Macros',
            entries: [
                makeEntry({ uid: 1, constant: true, content: 'Hello {{char}} and {{user}}.', contentSha256: 'm1', l1ContentSha256: 'm1' }),
                makeEntry({ uid: 2, constant: true, content: 'Current time is {{time}}.', contentSha256: 'm2', l1ContentSha256: 'm2' }),
                makeEntry({ uid: 3, constant: true, content: '<% if (true) { %>hi<% } %>', contentSha256: 'm3', l1ContentSha256: 'm3' }),
                makeEntry({ uid: 4, constant: true, content: 'Roll: {{roll:1d20}}', contentSha256: 'm4', l1ContentSha256: 'm4' }),
                makeEntry({ uid: 5, constant: true, content: 'State: {{get_chat_variable}}', contentSha256: 'm5', l1ContentSha256: 'm5' }),
                makeEntry({ uid: 6, constant: true, content: 'History: {{timeline}} and {{datebook}}.', contentSha256: 'm6', l1ContentSha256: 'm6' }),
                makeEntry({ uid: 7, constant: true, content: 'Choice: {{pick::a::b}}', contentSha256: 'm7', l1ContentSha256: 'm7' }),
                makeEntry({ uid: 8, constant: true, content: 'Slot: {{outlet::foo}}', contentSha256: 'm8', l1ContentSha256: 'm8' }),
                makeEntry({ uid: 9, constant: true, content: 'Msg: {{lastUserMessage}} / {{isodate}}', contentSha256: 'm9', l1ContentSha256: 'm9' }),
                makeEntry({ uid: 10, constant: true, content: 'Flag: {{hasglobalvar::quest}}', contentSha256: 'm10', l1ContentSha256: 'm10' }),
            ],
        },
    ]);

    const volatile = report.findings.filter(item => item.rule === 'volatile_constant');
    expect(volatile.map(item => item.uid)).toEqual([2, 3, 4, 5, 7, 8, 9, 10]);
    expect(volatile.every(item => item.severity === 'info')).toBe(true);
});

test('unreachable triggers: empty_keys, @@activate, zero_probability, outlet, and Rust-parity regex keys', () => {
    const report = runWorldInfoHealthCheck([
        {
            book: 'Triggers',
            entries: [
                makeEntry({ uid: 1, keys: ['   '], contentSha256: 't1', l1ContentSha256: 't1' }),
                makeEntry({ uid: 2, keys: [], vectorized: true, contentSha256: 't2', l1ContentSha256: 't2' }),
                makeEntry({ uid: 3, keys: ['dragon'], useProbability: true, probability: 0, contentSha256: 't3', l1ContentSha256: 't3' }),
                makeEntry({ uid: 4, keys: ['wyvern'], useProbability: false, probability: 0, contentSha256: 't4', l1ContentSha256: 't4' }),
                makeEntry({ uid: 5, keys: ['slot'], position: 7, outletName: '   ', contentSha256: 't5', l1ContentSha256: 't5' }),
                makeEntry({ uid: 6, keys: ['/[broken/i'], contentSha256: 't6', l1ContentSha256: 't6' }),
                makeEntry({ uid: 7, keys: ['/valid|ok/i'], selective: true, secondaryKeys: ['/(unclosed/g'], contentSha256: 't7', l1ContentSha256: 't7' }),
                makeEntry({ uid: 8, keys: ['/usr/bin/env', '/commands/help', '/a/b'], contentSha256: 't8', l1ContentSha256: 't8' }),
                makeEntry({ uid: 9, keys: ['knight'], selective: false, secondaryKeys: ['/(ignored/g'], contentSha256: 't9', l1ContentSha256: 't9' }),
                makeEntry({ uid: 10, keys: [], decorators: ['  @@ACTIVATE '], contentSha256: 't10', l1ContentSha256: 't10' }),
            ],
        },
    ]);

    expect(report.findings.filter(item => item.rule === 'empty_keys').map(item => item.uid)).toEqual([1]);
    expect(report.findings.filter(item => item.rule === 'zero_probability').map(item => item.uid)).toEqual([3]);
    expect(report.findings.filter(item => item.rule === 'outlet_missing_name').map(item => item.uid)).toEqual([5]);
    expect(report.findings.filter(item => item.rule === 'invalid_regex_key').map(item => item.uid)).toEqual([6, 7]);
});

test('noisy_short_key flags single ASCII chars and stopwords unless guarded', () => {
    const report = runWorldInfoHealthCheck([
        {
            book: 'Noisy',
            entries: [
                makeEntry({ uid: 1, keys: ['a'], contentSha256: 'n1', l1ContentSha256: 'n1' }),
                makeEntry({ uid: 2, keys: ['The'], contentSha256: 'n2', l1ContentSha256: 'n2' }),
                makeEntry({ uid: 3, keys: ['的'], contentSha256: 'n3', l1ContentSha256: 'n3' }),
                makeEntry({ uid: 4, keys: ['the'], matchWholeWords: true, contentSha256: 'n4', l1ContentSha256: 'n4' }),
                makeEntry({ uid: 5, keys: ['我'], selective: true, secondaryKeys: ['剑'], contentSha256: 'n5', l1ContentSha256: 'n5' }),
            ],
        },
    ]);

    const noisy = report.findings.filter(item => item.rule === 'noisy_short_key');
    expect(noisy.map(item => item.uid)).toEqual([1, 2, 3]);
    expect(noisy.every(item => item.severity === 'warning')).toBe(true);
});

test('duplicate content, duplicate keys, ignore_budget_heavy, and l1_stale', () => {
    const staleEntry = makeEntry({
        uid: 4,
        keys: ['unique4'],
        tokenCount: 320,
        contentSha256: 'new-hash',
        l1ContentSha256: 'old-hash',
    });
    const shortMismatch = makeEntry({
        uid: 5,
        keys: ['unique5'],
        tokenCount: 250,
        contentSha256: 'short-new',
        l1ContentSha256: 'short-old',
    });

    expect(isEntryL1Stale(staleEntry)).toBe(true);
    expect(isEntryL1Stale(shortMismatch)).toBe(false);

    const report = runWorldInfoHealthCheck([
        {
            book: 'Mix',
            entries: [
                makeEntry({ uid: 1, keys: ['Dragon', 'Wyrm'], contentSha256: 'dup-sha', l1ContentSha256: 'dup-sha', ignoreBudget: true, tokenCount: 650 }),
                makeEntry({ uid: 2, keys: ['wyrm', 'dragon'], contentSha256: 'dup-sha', l1ContentSha256: 'dup-sha', ignoreBudget: true, tokenCount: 600 }),
                makeEntry({ uid: 3, keys: ['Grouped'], inclusionGroup: 'g1', contentSha256: 'u3', l1ContentSha256: 'u3' }),
                makeEntry({ uid: 6, keys: ['grouped'], inclusionGroup: 'g1', contentSha256: 'u6', l1ContentSha256: 'u6' }),
                makeEntry({ uid: 7, keys: ['blankA'], content: '   ', contentSha256: 'blank-sha', l1ContentSha256: 'blank-sha' }),
                makeEntry({ uid: 8, keys: ['blankB'], content: '\n\t', contentSha256: 'blank-sha', l1ContentSha256: 'blank-sha' }),
                staleEntry,
                shortMismatch,
            ],
        },
    ]);

    const duplicates = report.findings.filter(item => item.rule === 'duplicate_content_or_keys');
    expect(duplicates).toHaveLength(2);
    expect(duplicates.some(item => item.severity === 'warning')).toBe(true);
    expect(duplicates.some(item => item.severity === 'info')).toBe(true);

    expect(report.findings.filter(item => item.rule === 'ignore_budget_heavy').map(item => item.uid)).toEqual([1]);
    expect(report.findings.filter(item => item.rule === 'l1_stale').map(item => item.uid)).toEqual([4]);
});

test('health score sorts findings by severity and caps score within 0..100', () => {
    const manyBroken: WorldInfoEntry[] = [];
    for (let uid = 1; uid <= 10; uid += 1) {
        manyBroken.push(
            makeEntry({
                uid,
                keys: [],
                tokenCount: 300,
                contentSha256: `sha-${uid}`,
                l1ContentSha256: 'stale',
            }),
        );
    }
    const report = runWorldInfoHealthCheck([{ book: 'Broken', entries: manyBroken }]);
    expect(report.summary.score).toBe(0);
    expect(report.summary.errorCount).toBe(10);
    expect(report.summary.infoCount).toBe(10);
    expect(report.findings[0]?.severity).toBe('error');
    expect(report.findings[report.findings.length - 1]?.severity).toBe('info');
});

test('compiler_large_blue_catalog emits info for enabled constant entries over 450 tokens', () => {
    const report = runWorldInfoHealthCheck([
        {
            book: 'Catalog',
            entries: [
                makeEntry({ uid: 1, constant: true, tokenCount: 450, contentSha256: 'c1', l1ContentSha256: 'c1' }),
                makeEntry({ uid: 2, constant: true, tokenCount: 451, contentSha256: 'c2', l1ContentSha256: 'c2' }),
                makeEntry({ uid: 3, constant: false, tokenCount: 700, keys: ['citadel'], contentSha256: 'c3', l1ContentSha256: 'c3' }),
                makeEntry({ uid: 4, disabled: true, constant: true, tokenCount: 900, contentSha256: 'c4', l1ContentSha256: 'c4' }),
            ],
        },
    ]);

    const catalogFindings = report.findings.filter(item => item.rule === 'compiler_large_blue_catalog');
    expect(catalogFindings).toHaveLength(1);
    expect(catalogFindings[0]?.uid).toBe(2);
    expect(catalogFindings[0]?.severity).toBe('info');
    expect(catalogFindings[0]?.tokens).toBe(451);
    expect(catalogFindings[0]?.titleKey).toBe('Large constant entry is a compiler catalog candidate');
});

test('compiler_ambiguous_short_key flags single-CJK keys unless guarded by positive selective secondary logic', () => {
    const report = runWorldInfoHealthCheck([
        {
            book: 'CjkKeys',
            entries: [
                makeEntry({ uid: 1, keys: ['龙'], contentSha256: 'k1', l1ContentSha256: 'k1' }),
                makeEntry({ uid: 2, keys: ['的'], contentSha256: 'k2', l1ContentSha256: 'k2' }),
                makeEntry({ uid: 3, keys: ['巨龙'], contentSha256: 'k3', l1ContentSha256: 'k3' }),
                makeEntry({ uid: 4, keys: ['剑'], matchWholeWords: true, contentSha256: 'k4', l1ContentSha256: 'k4' }),
                makeEntry({ uid: 5, keys: ['剑'], selective: true, selectiveLogic: 'AndAny', secondaryKeys: ['勇者'], contentSha256: 'k5', l1ContentSha256: 'k5' }),
                makeEntry({ uid: 6, constant: true, keys: ['王'], contentSha256: 'k6', l1ContentSha256: 'k6' }),
                makeEntry({ uid: 7, keys: ['火'], selective: true, selectiveLogic: 'AndAll', secondaryKeys: ['法师'], contentSha256: 'k7', l1ContentSha256: 'k7' }),
                makeEntry({ uid: 8, keys: ['冰'], selective: true, selectiveLogic: 'NotAny', secondaryKeys: ['雪'], contentSha256: 'k8', l1ContentSha256: 'k8' }),
                makeEntry({ uid: 9, keys: ['风'], selective: true, selectiveLogic: 'NotAll', secondaryKeys: ['云'], contentSha256: 'k9', l1ContentSha256: 'k9' }),
            ],
        },
    ]);

    const cjkFindings = report.findings.filter(item => item.rule === 'compiler_ambiguous_short_key');
    expect(cjkFindings.map(item => item.uid)).toEqual([1, 4, 8, 9]);
    expect(cjkFindings.every(item => item.severity === 'info')).toBe(true);
    expect(cjkFindings.find(item => item.uid === 1)?.detailParams).toEqual({ keys: '"龙"' });
    expect(cjkFindings.find(item => item.uid === 4)?.detailParams).toEqual({ keys: '"剑"' });
    expect(report.findings.filter(item => item.rule === 'noisy_short_key').map(item => item.uid)).toEqual([2]);
});
