import { expect, test } from '@rstest/core';

import type { PromptProvenance, ProvenancePiece, RequestView } from './RequestInspectorContract';
import { type Comparable, compareRequests } from './compare';
import { requestMessages } from './outline';

const tr = (key: string) => key;
const text = (value: string) => ({ type: 'text' as const, text: value, cacheBreakpoint: false });

type Entry = { role: string; text: string; name?: string; chat?: number; tail?: boolean };

const chat = (id: number, value = `line ${id}`): Entry => ({ role: id % 2 ? 'assistant' : 'user', text: value, chat: id });
const prompt = (name: string, value: string, tail = false): Entry => ({ role: 'system', text: value, name, tail });

function request(entries: Entry[], withProvenance: boolean): Comparable {
    const view: RequestView = {
        kind: 'chat',
        system: [],
        messages: entries.map(entry => ({ role: entry.role, parts: [text(entry.text)] })),
        tools: [],
        parameters: [],
    };
    const pieces: ProvenancePiece[] = entries.map((entry, messageIndex) => ({
        segment: entry.chat !== undefined ? 'history' : (entry.tail ? 'ephemeral_tail' : 'static_prefix'),
        sourceKind: entry.chat !== undefined ? 'chat' : 'preset',
        identifier: entry.chat !== undefined ? `chat:${entry.chat}` : (entry.name ?? `p${messageIndex}`),
        label: entry.chat !== undefined ? `Message #${entry.chat}` : (entry.name ?? ''),
        tokens: 1,
        cachePinned: !entry.tail,
        messageIndex,
    }));
    const provenance: PromptProvenance = {
        staticPrefixEndIndex: entries.filter(e => e.chat === undefined && !e.tail).length,
        historyEndIndex: entries.filter(e => !e.tail).length,
        totalTokens: pieces.length,
        staticPrefixTokens: pieces.filter(p => p.segment === 'static_prefix').length,
        historyTokens: pieces.filter(p => p.segment === 'history').length,
        ephemeralTailTokens: pieces.filter(p => p.segment === 'ephemeral_tail').length,
        pieces,
    };
    return {
        view: { request: view },
        provenance: withProvenance ? provenance : null,
    };
}

function differing(base: Comparable, compared: Comparable): string[] {
    const { outline } = compareRequests(base, compared, tr);
    const signs = { added: '+', removed: '-', changed: '~' };
    return requestMessages(outline).flatMap(message => message.rows)
        .flatMap(row => row.change ? [`${signs[row.change.kind]} ${row.name || row.lead}`] : []);
}

test('a conversation that grows while StaticPrefix and EphemeralTail stay intact only gains its new messages', () => {
    const tail = prompt('note', 'Stay in the scene.', true);
    const turn = (withProvenance: boolean, last: number) => {
        const messages = Array.from({ length: last + 1 }, (_, id) => chat(id));
        return request([prompt('main', 'You are a narrator.'), ...messages, tail], withProvenance);
    };

    expect(differing(turn(true, 4), turn(true, 6))).toEqual(['+ Chat #5', '+ Chat #6']);
    expect(differing(turn(false, 4), turn(false, 6))).toEqual(['+ line 5', '+ line 6']);

    const { added, removed, changed, same } = compareRequests(turn(true, 4), turn(true, 6), tr);
    expect({ added, removed, changed, same }).toEqual({ added: 2, removed: 0, changed: 1, same: 7 });
});

test('another conversation is replaced as a whole, though its messages have the same ids', () => {
    const conversation = (word: string, length: number) => request(
        [prompt('main', 'You are a narrator.'), ...Array.from({ length }, (_, id) => chat(id, `${word} ${id}`))],
        true,
    );
    const { added, removed, changed, same } = compareRequests(conversation('harbour', 8), conversation('lighthouse', 12), tr);
    expect({ added, removed, changed, same }).toEqual({ added: 12, removed: 8, changed: 1, same: 1 });
});

test('ephemeral tail edits highlight word-level changes while StaticPrefix stays unchanged', () => {
    const base = request([prompt('main', 'You are a narrator.'), chat(0), prompt('style', 'Keep it short.', true)], true);
    const edited = request([prompt('main', 'You are a narrator.'), chat(0), prompt('style', 'Keep it very short.', true)], true);

    expect(differing(base, edited)).toEqual(['~ style']);
    const { outline } = compareRequests(base, edited, tr);
    const rows = requestMessages(outline).flatMap(message => message.rows).filter(row => row.change);
    expect(rows.map(row => row.change)).toEqual([{ kind: 'changed', added: 1, removed: 1, mark: { op: 'added', start: 8, end: 12 } }]);
    expect(rows[0]?.lead.slice(8, 12)).toBe('very');
});

test('WorldInfo retrieval trace in outline head reports changes only when the trace differs', () => {
    const withTrace = (usedTokens: number, dropped: boolean): Comparable => {
        const base = request([prompt('main', 'You are a narrator.'), chat(0)], true);
        return {
            ...base,
            provenance: {
                ...base.provenance!,
                worldInfoTrace: {
                    effectiveTokenBudget: 1024, usedTokens, l0Tokens: 0,
                    entries: [{
                        book: 'Lore', uid: 1, comment: 'Entry', tier: 'tier_a',
                        sources: ['green_light'], rawScore: 1, fusedScore: 1,
                        injectedLevel: dropped ? 'dropped' : 'l2', tokens: usedTokens,
                        ...(dropped ? { droppedReason: 'budget_exceeded' } : {}),
                    }],
                },
            },
        };
    };

    const same = compareRequests(withTrace(120, false), withTrace(120, false), tr);
    expect(same.outline.head.find(row => row.id === 'worldinfo_trace')?.change).toBeNull();

    const diff = compareRequests(withTrace(120, false), withTrace(60, true), tr);
    const traceRow = diff.outline.head.find(row => row.id === 'worldinfo_trace');
    expect(traceRow?.change?.kind).toBe('changed');
    expect(traceRow?.lead).toContain('120 → 60 tokens');
    expect(traceRow?.lead).toContain('Dropped 0 → 1');
});
