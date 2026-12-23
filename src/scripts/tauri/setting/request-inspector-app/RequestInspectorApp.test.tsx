import { act, fireEvent, within } from '@testing-library/react';
import { afterEach, expect, test } from '@rstest/core';

import { mountTauriTavernRequestInspectorApp } from './RequestInspectorApp';
import type {
    EarlierPreview, LogIndexEntry, LogView, PromptProvenance, RequestInspectorActions, RequestInspectorHandle,
    RequestInspectorMountOptions, RequestPreview, WorldInfoEntryRef,
} from './RequestInspectorContract';

declare global {
    // The mount creates its React root directly, so act() needs the opt-in.
    var IS_REACT_ACT_ENVIRONMENT: boolean | undefined;
}
globalThis.IS_REACT_ACT_ENVIRONMENT = true;

const tr = (key: string) => key;
const handles: RequestInspectorHandle[] = [];

afterEach(() => {
    for (const handle of handles.splice(0)) act(() => handle.unmount());
});

const text = (value: string) => ({ type: 'text' as const, text: value, cacheBreakpoint: false });

function indexEntry(id: number): LogIndexEntry {
    return {
        id, timestampMs: 1750000000000 + id * 1000, level: 'INFO', ok: true,
        source: `source-${id}`, model: `model-${id}`, endpoint: 'https://api.example.com/v1/chat',
        durationMs: 100 + id, stream: true,
    };
}

function logView(id: number): LogView {
    return {
        ...indexEntry(id),
        responseRawKind: 'json',
        view: {
            request: { kind: 'chat', system: [], messages: [{ role: 'user', parts: [text(`request-${id}`)] }], tools: [], parameters: [] },
        },
    };
}

function createHarness(
    preview: RequestPreview | null = null,
    earlier: EarlierPreview | null = null,
    options: { withOpenEntry?: boolean } = {},
) {
    let handler: ((entry: LogIndexEntry) => void) | null = null;
    let keepError: Error | null = null;
    const gatedViews = new Map<number, () => void>();
    let indexResolver: ((entries: LogIndexEntry[]) => void) | null = null;
    let indexRejecter: ((error: Error) => void) | null = null;
    const errors: Error[] = [];
    const openedEntries: WorldInfoEntryRef[] = [];

    const actions: RequestInspectorActions = {
        copyText: () => Promise.resolve(),
        openTextViewer: () => Promise.resolve(),
        ...(options.withOpenEntry ? {
            openWorldInfoEntry: (ref: WorldInfoEntryRef) => { openedEntries.push(ref); return Promise.resolve({ opened: true }); },
        } : {}),
        reportError: (error) => {
            if (!(error instanceof Error)) throw new TypeError('expected an Error');
            errors.push(error);
        },
        errorText: error => String(error),
    };
    const client: RequestInspectorMountOptions['client'] = {
        index: () => new Promise((resolve, reject) => {
            indexResolver = resolve;
            indexRejecter = reject;
        }),
        getLogView: id => new Promise((resolve) => {
            if (gatedViews.has(id)) {
                gatedViews.set(id, () => resolve(logView(id)));
                return;
            }
            resolve(logView(id));
        }),
        getLogText: id => Promise.resolve({ requestReadable: `request-${id}`, responseReadable: `response-${id}` }),
        getRaw: id => Promise.resolve({ id, requestRaw: '{}', responseRaw: '{}', responseRawKind: 'json' }),
        subscribeIndex: (next) => {
            handler = next;
            return Promise.resolve(() => {
                if (handler === next) handler = null;
            });
        },
        setKeep: () => keepError ? Promise.reject(keepError) : Promise.resolve(),
        preview: () => preview
            ? Promise.resolve({ preview, timestampMs: 1750000100000, earlier })
            : Promise.reject(new Error('no preview')),
    };

    return {
        client, actions, errors, openedEntries,
        emit: (entry: LogIndexEntry) => handler?.(entry),
        gateView: (id: number) => void gatedViews.set(id, () => {}),
        releaseView: (id: number) => { gatedViews.get(id)?.(); gatedViews.delete(id); },
        setKeepError: (error: Error | null) => { keepError = error; },
        resolveIndex: (entries: LogIndexEntry[]) => indexResolver?.(entries),
        rejectIndex: (error: Error) => indexRejecter?.(error),
    };
}

function mountApp(harness: ReturnType<typeof createHarness>, ids: number[], select: 'preview' | 'latest' = 'latest') {
    const container = document.createElement('div');
    document.body.append(container);
    act(() => {
        handles.push(mountTauriTavernRequestInspectorApp(container, {
            keep: 5, entries: ids.map(indexEntry), select, client: harness.client, actions: harness.actions, tr,
        }));
    });
    return container;
}

async function flushAct(action?: () => void): Promise<void> {
    await act(async () => {
        action?.();
        await Promise.resolve();
    });
}

function logSelect(container: HTMLElement): HTMLSelectElement {
    return within(container).getByRole<HTMLSelectElement>('combobox', { name: 'Sent requests' });
}

function logIds(container: HTMLElement): number[] {
    return Array.from(logSelect(container).options, option => Number(option.value)).filter(Boolean);
}

test('a fetch rewrite is informational even without compiler provenance', async () => {
    const harness = createHarness();
    harness.client.getLogView = id => Promise.resolve({
        ...logView(id),
        fetchRewrite: id === 1 ? null : {
            beforeBytes: 120, afterBytes: 175, beforeMessageCount: 3, afterMessageCount: 4,
            messagesAdded: 2, messagesRemoved: 1, messagesModified: 1,
            changedFields: ['model', 'messages'], modelBefore: 'old', modelAfter: 'new',
        },
    });
    const container = mountApp(harness, [1, 2]);
    await flushAct();
    const summary = within(container).getByText(/Plugin fetch rewrite/);
    expect(summary.textContent).toContain('120 → 175 bytes');
    fireEvent.click(summary);
    const notice = summary.closest('details');
    expect(notice?.classList.contains('tt-ri-error')).toBe(false);
    expect(notice?.textContent).toContain('Messages: 3 → 4 · Added 2 · Removed 1 · Changed 1');
    expect(notice?.textContent).toContain('model, messages');
    expect(notice?.textContent).toContain('old → new');
    fireEvent.change(logSelect(container), { target: { value: '1' } });
    await flushAct();
    expect(container.textContent).not.toContain('Plugin fetch rewrite');
});

test('the log selection follows the latest, stays on a pinned entry, and falls back when it is trimmed', async () => {
    const harness = createHarness();
    const container = mountApp(harness, [1, 2, 3, 4, 5]);
    await flushAct();

    await flushAct(() => harness.emit(indexEntry(6)));
    expect(logSelect(container).value).toBe('6');
    expect(logIds(container)).toHaveLength(5);
    expect(container.textContent).toContain('source-6');

    fireEvent.change(logSelect(container), { target: { value: '5' } });
    await flushAct();
    await flushAct(() => harness.emit(indexEntry(7)));
    expect(logSelect(container).value).toBe('5');
    expect(container.textContent).toContain('source-5');

    await flushAct(() => {
        harness.emit(indexEntry(8));
        harness.emit(indexEntry(9));
        harness.emit(indexEntry(10));
    });
    expect(logSelect(container).value).toBe('6');
    expect(logIds(container)).toHaveLength(5);
    expect(container.textContent).toContain('source-6');
});

test('a view that loads late does not replace the current selection', async () => {
    const harness = createHarness();
    harness.gateView(4);
    harness.gateView(5);
    const container = mountApp(harness, [4, 5]);
    await flushAct();

    // Selection starts at the newest, 5; move to 4 while 5 is still loading.
    fireEvent.change(logSelect(container), { target: { value: '4' } });
    await flushAct(() => harness.releaseView(5));
    expect(container.textContent).toContain('Loading...');
    expect(container.textContent).not.toContain('request-5');

    await flushAct(() => harness.releaseView(4));
    expect(container.textContent).toContain('request-4');
});

test('opening a row keeps the keyboard focus on it', async () => {
    const container = mountApp(createHarness(), [1]);
    await flushAct();

    const row = within(container).getByRole('button', { name: /request-1/u });
    row.focus();
    fireEvent.click(row);
    expect(row.getAttribute('aria-expanded')).toBe('true');
    expect(document.activeElement).toBe(row);
});

test('keep applies in two phases: a failure commits nothing, a failed reload keeps the new keep', async () => {
    const harness = createHarness();
    const container = mountApp(harness, [1, 2, 3, 4, 5]);
    const view = within(container);
    await flushAct();
    fireEvent.click(view.getByRole('button', { name: 'More' }));
    const keepInput = view.getByRole<HTMLInputElement>('spinbutton', { name: 'Sent requests kept' });

    fireEvent.change(keepInput, { target: { value: '3.5' } });
    fireEvent.click(view.getByRole('button', { name: 'Apply' }));
    expect(harness.errors[0]?.message).toContain('positive whole number');
    expect(logIds(container)).toHaveLength(5);

    harness.setKeepError(new Error('persist keep failed'));
    fireEvent.change(keepInput, { target: { value: '3' } });
    fireEvent.click(view.getByRole('button', { name: 'Apply' }));
    await flushAct();
    expect(harness.errors).toHaveLength(2);
    expect(logIds(container)).toHaveLength(5);
    expect(keepInput.value).toBe('3');

    // A successful setKeep trims at once; a failing index reload reports but
    // never reverts the persisted keep.
    harness.setKeepError(null);
    fireEvent.click(view.getByRole('button', { name: 'Apply' }));
    await flushAct();
    expect(logIds(container)).toEqual([5, 4, 3]);
    expect(logSelect(container).value).toBe('5');
    await flushAct(() => harness.rejectIndex(new Error('index reload failed')));
    expect(harness.errors).toHaveLength(3);
    expect(logIds(container)).toEqual([5, 4, 3]);
});

test('a keep reload trusts the host snapshot, merges raced events and drops a late duplicate', async () => {
    const harness = createHarness();
    const container = mountApp(harness, [1, 2, 3, 4, 5]);
    const view = within(container);
    await flushAct();
    fireEvent.click(view.getByRole('button', { name: 'More' }));

    fireEvent.click(view.getByRole('button', { name: 'Apply' }));
    await flushAct();
    await flushAct(() => harness.resolveIndex([2, 3, 4, 5, 6].map(indexEntry)));
    expect(logIds(container)).toEqual([6, 5, 4, 3, 2]);
    expect(logSelect(container).value).toBe('6');

    // The matching event may arrive after the snapshot response.
    await flushAct(() => harness.emit(indexEntry(6)));
    expect(logIds(container)).toEqual([6, 5, 4, 3, 2]);

    // An event arriving while the next snapshot is pending is appended once.
    fireEvent.click(view.getByRole('button', { name: 'Apply' }));
    await flushAct();
    await flushAct(() => harness.emit(indexEntry(7)));
    await flushAct(() => harness.resolveIndex([2, 3, 4, 5, 6].map(indexEntry)));
    expect(logIds(container)).toEqual([7, 6, 5, 4, 3]);
    expect(logSelect(container).value).toBe('7');
});

test('a preview is outlined by Rust-native provenance, WorldInfo retrieval trace, and EJS template trace', async () => {
    const provenance: PromptProvenance = {
        staticPrefixEndIndex: 1, historyEndIndex: 12,
        totalTokens: 120, staticPrefixTokens: 30, historyTokens: 55, ephemeralTailTokens: 35,
        pieces: [
            { segment: 'static_prefix', sourceKind: 'preset', identifier: 'main', label: 'Main Prompt', tokens: 10, cachePinned: true, messageIndex: 0 },
            { segment: 'static_prefix', sourceKind: 'worldinfo_l0', identifier: 'worldinfo_l0_catalog', label: 'WorldInfo L0 Catalog', tokens: 20, cachePinned: true, messageIndex: 0 },
            ...Array.from({ length: 9 }, (_, id) => ({
                segment: 'history' as const, sourceKind: 'chat' as const,
                identifier: `chat:${id}`, label: `Message #${id}`, tokens: 5, cachePinned: true, messageIndex: id + 1,
            })),
            { segment: 'history', sourceKind: 'chat', identifier: 'chat:9', label: 'Message #9', tokens: 7, cachePinned: true, messageIndex: 10 },
            { segment: 'history', sourceKind: 'chat', identifier: 'chat:10', label: 'Message #10', tokens: 3, cachePinned: true, messageIndex: 11 },
            { segment: 'ephemeral_tail', sourceKind: 'worldinfo_l1', identifier: 'worldinfo:Lore#42', label: 'Astral Compass', tokens: 20, cachePinned: false, messageIndex: 12 },
            { segment: 'ephemeral_tail', sourceKind: 'template_inject', identifier: 'boss_aura', label: 'Template @INJECT: boss_aura', tokens: 15, cachePinned: false, messageIndex: 12 },
        ],
        worldInfoTrace: {
            effectiveTokenBudget: 2048, usedTokens: 480, l0Tokens: 20, safetyCeiling: 3072, strategy: 'character_first',
            pools: {
                localConstantTokens: 120, globalConstantTokens: 80, volatileConstantTokens: 60,
                localDynamicTokens: 140, globalDynamicTokens: 80, outletTokens: 0,
                globalConstantCeiling: 600, globalDynamicCap: 400,
                admittedCount: 2, droppedCount: 1, ejsRollbackCount: 1,
            },
            entries: [
                { book: 'Lore', uid: 42, comment: 'Astral Compass', tier: 'tier_a', sources: ['green_light', 'graph'], rawScore: 0.85, fusedScore: 0.92, injectedLevel: 'l1', tokens: 140, scope: 'character' },
                { book: 'Lore', uid: 7, comment: 'Weather Clock', tier: 'tier_a_constant_dynamic', sources: ['constant'], rawScore: 100, fusedScore: 100, injectedLevel: 'l2', tokens: 60, scope: 'chat', volatileIsolated: true },
                { book: 'GlobalLore', uid: 99, comment: 'Archival Ledger', tier: 'tier_b', sources: ['fts5'], rawScore: 0.41, fusedScore: 0.55, injectedLevel: 'dropped', tokens: 320, scope: 'global', droppedReason: 'global_dynamic_pool_exceeded', ejsRolledBack: true },
            ],
            diagnostics: ['global dynamic cap engaged at 400 tokens'],
        },
        templateTrace: {
            durationMs: 4,
            mutations: [{ scope: 'local', key: 'hero.hp', previousValue: 100, nextValue: 90, source: 'preset:main' }],
            errors: [],
        },
    };
    const preview: RequestPreview = {
        source: 'custom', model: 'model-x', endpoint: 'https://api.example.com/v1/chat/completions',
        requestRaw: '{}', requestReadable: '',
        view: {
            request: {
                kind: 'chat', system: [], tools: [], parameters: [],
                messages: [
                    { role: 'system', parts: [text('You are a narrator.\n<worldinfo_catalog>Lore#42</worldinfo_catalog>')] },
                    ...Array.from({ length: 9 }, (_, id) => ({ role: id % 2 ? 'assistant' : 'user', parts: [text(`line ${id}`)] })),
                    { role: 'assistant', parts: [{ type: 'toolCall' as const, id: 'call_1', name: 'read_state', arguments: { target: 'keeper' } }] },
                    { role: 'tool', parts: [{ type: 'toolResult' as const, callId: 'call_1', parts: [text('{"hp":62}')] }] },
                    { role: 'system', parts: [text('<worldinfo_context>Astral Compass</worldinfo_context>\nBoss aura active')] },
                ],
            },
        },
        provenance,
    };
    const harness = createHarness(preview, null, { withOpenEntry: true });
    const container = mountApp(harness, [1], 'preview');
    const view = within(container);
    await flushAct();

    // Native Rust provenance, WorldInfo retrieval trace, and EJS template mutation trace appear in outline head.
    const provenanceButton = view.getByRole('button', { name: /Provenance 15/u });
    expect(provenanceButton.textContent).toContain('Static prefix 30');
    fireEvent.click(provenanceButton);
    expect(container.textContent).toContain('Main Prompt');
    expect(container.textContent).toContain('Template @INJECT: boss_aura');

    const wiButton = view.getByRole('button', { name: /WorldInfo retrieval 3/u });
    expect(wiButton.textContent).toContain('480 / 2,048 tokens');
    expect(wiButton.textContent).toContain('1 dropped');
    expect(wiButton.textContent).toContain('1 KV isolated');
    expect(wiButton.textContent).toContain('1 EJS rolled back');
    fireEvent.click(wiButton);

    // Pool budget overview, segmented bar, strategy, badges, diagnostics, and filtering.
    const wiRoot = container.querySelector('.tt-ri-wi');
    if (!(wiRoot instanceof HTMLElement)) throw new Error('expected WorldInfoTracePanel');
    const wiPanel = within(wiRoot);
    expect(wiPanel.getByRole('img', { name: /Local constant 120.*Volatile constant 60/u })).toBeTruthy();
    expect(wiRoot.textContent).toContain('Character first');
    expect(wiRoot.textContent).toContain('Global constant');
    expect(wiRoot.textContent).toContain('Local dynamic');
    expect(wiRoot.textContent).toContain('Lore#42');
    expect(wiRoot.textContent).toContain('Green-light');
    expect(wiRoot.textContent).toContain('Global dynamic pool cap');
    expect(wiRoot.textContent).toContain('Engine diagnostics (1)');

    fireEvent.click(wiPanel.getByRole('button', { name: 'Dropped (1)' }));
    expect(wiPanel.queryByText('Astral Compass')).toBeNull();
    expect(wiPanel.getByText('Archival Ledger')).toBeTruthy();
    fireEvent.click(wiPanel.getByRole('button', { name: 'KV isolated (1)' }));
    expect(wiPanel.getByText('Weather Clock')).toBeTruthy();
    expect(wiPanel.queryByText('Archival Ledger')).toBeNull();
    fireEvent.click(wiPanel.getByRole('button', { name: 'EJS rolled back (1)' }));
    expect(wiPanel.getByText('Archival Ledger')).toBeTruthy();
    fireEvent.click(wiPanel.getByRole('button', { name: /Open entry/u }));
    expect(harness.openedEntries).toEqual([{ world: 'GlobalLore', uid: 99 }]);

    const tplButton = view.getByRole('button', { name: /Template execution/u });
    expect(tplButton.textContent).toContain('4 ms');
    fireEvent.click(tplButton);
    expect(container.textContent).toContain('[local] hero.hp');
    expect(container.textContent).toContain('100 → 90');

    // Eleven conversation messages in a row: all but the last two fold into one line.
    const fold = view.getByRole('button', { name: /Chat #0–#8/u });
    expect(fold.textContent).toContain('9 messages');
    expect(view.queryByText('line 3')).toBeNull();
    expect(view.getByRole('button', { name: /Chat #9.*read_state\(target: "keeper"\)/u })).toBeTruthy();
    expect(view.getByRole('button', { name: /read_state result.*\{"hp":62\}/u })).toBeTruthy();

    // A request sent meanwhile does not take the preview away.
    await flushAct(() => harness.emit(indexEntry(2)));
    expect(view.getByRole('button', { name: 'Preview request' }).getAttribute('aria-pressed')).toBe('true');
});

async function mountProvenanceLog(overrides: Partial<PromptProvenance>) {
    const harness = createHarness();
    harness.client.getLogView = id => Promise.resolve({
        ...logView(id),
        provenance: {
            staticPrefixEndIndex: 0, historyEndIndex: 1, totalTokens: 0,
            staticPrefixTokens: 0, historyTokens: 0, ephemeralTailTokens: 0, pieces: [], ...overrides,
        },
    });
    const container = mountApp(harness, [1]);
    await flushAct();
    return container;
}

test('older log meta without WorldInfo pool breakdown renders cleanly without openEntry', async () => {
    const container = await mountProvenanceLog({
        totalTokens: 90, historyTokens: 90,
        worldInfoTrace: {
            effectiveTokenBudget: 1024, usedTokens: 90, l0Tokens: 0,
            entries: [{
                book: 'LegacyBook', uid: 3, comment: 'Old Entry', tier: 'tier_a',
                sources: ['green_light'], rawScore: 1, fusedScore: 1, injectedLevel: 'l2', tokens: 90,
            }],
        },
    });
    const view = within(container);
    fireEvent.click(view.getByRole('button', { name: /WorldInfo retrieval 1/u }));
    expect(container.textContent).toContain('90 / 1,024 tokens');
    expect(container.textContent).toContain('Old Entry');
    expect(view.queryByRole('button', { name: /Open entry/u })).toBeNull();
});

test('template trace omitting errors (Rust skip_serializing_if wire JSON) renders cleanly', async () => {
    const container = await mountProvenanceLog({ templateTrace: { durationMs: 4, mutations: [] } });
    const row = within(container).getByText('Template execution').closest('.tt-ri-row');
    expect(row?.textContent).toContain('4 ms');
    expect(row?.textContent).toContain('0 variable mutations');
    expect(container.querySelector('.tt-ri-notice.tt-ri-error')).toBeNull();
});

test('WorldInfo trace entries with non-finite or missing rawScore/fusedScore render cleanly', async () => {
    const container = await mountProvenanceLog({
        worldInfoTrace: {
            effectiveTokenBudget: 1024, usedTokens: 90, l0Tokens: 0,
            entries: [
                { book: 'Lore', uid: 1, comment: 'NaN Raw', tier: 'tier_a', sources: ['fts5'], rawScore: Number.NaN, fusedScore: 1.5, injectedLevel: 'l1', tokens: 30 },
                { book: 'Lore', uid: 2, comment: 'Missing Raw', tier: 'tier_a', sources: ['fts5'], rawScore: undefined as unknown as number, fusedScore: 1.5, injectedLevel: 'l1', tokens: 30 },
                { book: 'Lore', uid: 3, comment: 'Missing Fused', tier: 'tier_a', sources: ['fts5'], rawScore: 0.75, fusedScore: null as unknown as number, injectedLevel: 'l2', tokens: 30 },
            ],
        },
    });
    fireEvent.click(within(container).getByRole('button', { name: /WorldInfo retrieval 3/u }));
    expect(container.textContent).toContain('NaN Raw');
    expect(container.textContent).toContain('Missing Raw');
    expect(container.textContent).toContain('Score 1.50');
    expect(container.textContent).toContain('Missing Fused');
    expect(container.textContent).toContain('raw 0.75');
});

test('a comparison lists what differs from the request before, and the base can be changed', async () => {
    const previewOf = (style: string, temperature: number): RequestPreview => ({
        source: 'custom', model: 'model-x', endpoint: 'https://api.example.com/v1/chat/completions',
        requestRaw: '{}', requestReadable: '',
        view: {
            request: {
                kind: 'chat', system: [], tools: [],
                messages: [
                    { role: 'system', parts: [text('You are a narrator.')] },
                    { role: 'user', parts: [text('Open the door.')] },
                    { role: 'system', parts: [text(style)] },
                ],
                parameters: [{ key: 'temperature', path: '/temperature', value: temperature }],
            },
        },
        provenance: {
            staticPrefixEndIndex: 1, historyEndIndex: 2,
            totalTokens: 22, staticPrefixTokens: 10, historyTokens: 4, ephemeralTailTokens: 8,
            pieces: [
                { segment: 'static_prefix', sourceKind: 'preset', identifier: 'main', label: 'Main Prompt', tokens: 10, cachePinned: true, messageIndex: 0 },
                { segment: 'history', sourceKind: 'chat', identifier: 'chat:0', label: 'Message #0', tokens: 4, cachePinned: true, messageIndex: 1 },
                { segment: 'ephemeral_tail', sourceKind: 'preset', identifier: 'style', label: 'Style', tokens: 8, cachePinned: false, messageIndex: 2 },
            ],
        },
    });
    // Assembled after the one sent request, so it is the nearest base.
    const earlier = { ...previewOf('Keep a restrained tone.', 1), timestampMs: 1750000050000 };
    const harness = createHarness(previewOf('Keep a cold tone.', 0.8), earlier);
    const container = mountApp(harness, [1], 'preview');
    const view = within(container);
    await flushAct();
    await flushAct(() => fireEvent.click(view.getByRole('button', { name: 'Compare' })));

    const base = view.getByRole<HTMLSelectElement>('combobox', { name: 'Compared with' });
    expect(base.value).toBe('earlier');
    expect(view.getByRole('button', { name: /Changed.*Parameters.*temperature 1 → 0\.8/u })).toBeTruthy();
    expect(view.getByRole('button', { name: /2 unchanged.*Main Prompt/u })).toBeTruthy();
    expect(view.queryByText('Open the door.')).toBeNull();

    const style = view.getByRole('button', { name: /Changed.*Style.*Keep a cold tone\./u });
    expect(style.querySelector('ins')?.textContent).toBe('cold');
    await flushAct(() => fireEvent.click(style));
    const lines = [...container.querySelectorAll('.tt-ri-diff-line')].map(line => `${line.getAttribute('data-op')}: ${line.textContent}`);
    expect(lines).toEqual(['removed: −Keep a restrained tone.', 'added: +Keep a cold tone.']);

    await flushAct(() => fireEvent.change(base, { target: { value: '1' } }));
    await flushAct();
    expect(view.getByRole('button', { name: /Removed.*request-1/u })).toBeTruthy();
    expect(view.getByRole('button', { name: /Added.*Main Prompt.*You are a narrator\./u })).toBeTruthy();
});
