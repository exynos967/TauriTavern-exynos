import { act, fireEvent, within } from '@testing-library/react';
import { afterEach, expect, test } from '@rstest/core';

import { mountTauriTavernRequestInspectorApp } from './RequestInspectorApp';
import type {
    EarlierPreview, LogIndexEntry, LogView, PromptProvenance, RequestInspectorActions, RequestInspectorHandle,
    RequestInspectorMountOptions, RequestPreview,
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

function createHarness(preview: RequestPreview | null = null, earlier: EarlierPreview | null = null) {
    let handler: ((entry: LogIndexEntry) => void) | null = null;
    let keepError: Error | null = null;
    const gatedViews = new Map<number, () => void>();
    let indexResolver: ((entries: LogIndexEntry[]) => void) | null = null;
    let indexRejecter: ((error: Error) => void) | null = null;
    const errors: Error[] = [];

    const actions: RequestInspectorActions = {
        copyText: () => Promise.resolve(),
        openTextViewer: () => Promise.resolve(),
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
        client,
        actions,
        errors,
        emit: (entry: LogIndexEntry) => handler?.(entry),
        gateView: (id: number) => void gatedViews.set(id, () => {}),
        releaseView: (id: number) => {
            gatedViews.get(id)?.();
            gatedViews.delete(id);
        },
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
        staticPrefixEndIndex: 1,
        historyEndIndex: 12,
        totalTokens: 120,
        staticPrefixTokens: 30,
        historyTokens: 55,
        ephemeralTailTokens: 35,
        pieces: [
            { segment: 'staticPrefix', sourceKind: 'preset', identifier: 'main', label: 'Main Prompt', tokens: 10, cachePinned: true, messageIndex: 0 },
            { segment: 'staticPrefix', sourceKind: 'worldinfoL0', identifier: 'worldinfo_l0_catalog', label: 'WorldInfo L0 Catalog', tokens: 20, cachePinned: true, messageIndex: 0 },
            ...Array.from({ length: 9 }, (_, id) => ({
                segment: 'history' as const,
                sourceKind: 'chat' as const,
                identifier: `chat:${id}`,
                label: `Message #${id}`,
                tokens: 5,
                cachePinned: true,
                messageIndex: id + 1,
            })),
            { segment: 'history', sourceKind: 'chat', identifier: 'chat:9', label: 'Message #9', tokens: 7, cachePinned: true, messageIndex: 10 },
            { segment: 'history', sourceKind: 'chat', identifier: 'chat:10', label: 'Message #10', tokens: 3, cachePinned: true, messageIndex: 11 },
            { segment: 'ephemeralTail', sourceKind: 'worldinfoL1', identifier: 'worldinfo:Lore#42', label: 'Astral Compass', tokens: 20, cachePinned: false, messageIndex: 12 },
            { segment: 'ephemeralTail', sourceKind: 'templateInject', identifier: 'boss_aura', label: 'Template @INJECT: boss_aura', tokens: 15, cachePinned: false, messageIndex: 12 },
        ],
        worldInfoTrace: {
            effectiveBudgetTokens: 2048,
            usedTokens: 20,
            l0CatalogTokens: 20,
            entries: [{
                book: 'Lore',
                uid: 42,
                comment: 'Astral Compass',
                sources: ['greenLight', 'graph'],
                score: 0.92,
                injectedLevel: 'l1',
                tokens: 20,
            }],
        },
        templateTrace: {
            durationMs: 4,
            mutations: [{
                scope: 'local',
                key: 'hero.hp',
                previousValue: 100,
                nextValue: 90,
                source: 'preset:main',
            }],
            errors: [],
        },
    };
    const preview: RequestPreview = {
        source: 'custom',
        model: 'model-x',
        endpoint: 'https://api.example.com/v1/chat/completions',
        requestRaw: '{}',
        requestReadable: '',
        view: {
            request: {
                kind: 'chat',
                system: [],
                messages: [
                    { role: 'system', parts: [text('You are a narrator.\n<worldinfo_catalog>Lore#42</worldinfo_catalog>')] },
                    ...Array.from({ length: 9 }, (_, id) => ({ role: id % 2 ? 'assistant' : 'user', parts: [text(`line ${id}`)] })),
                    { role: 'assistant', parts: [{ type: 'toolCall' as const, id: 'call_1', name: 'read_state', arguments: { target: 'keeper' } }] },
                    { role: 'tool', parts: [{ type: 'toolResult' as const, callId: 'call_1', parts: [text('{"hp":62}')] }] },
                    { role: 'system', parts: [text('<worldinfo_context>Astral Compass</worldinfo_context>\nBoss aura active')] },
                ],
                tools: [],
                parameters: [],
            },
        },
        provenance,
    };
    const harness = createHarness(preview);
    const container = mountApp(harness, [1], 'preview');
    const view = within(container);
    await flushAct();

    // Native Rust provenance, WorldInfo retrieval trace, and EJS template mutation trace appear in outline head.
    const provenanceButton = view.getByRole('button', { name: /Provenance 15/u });
    expect(provenanceButton.textContent).toContain('Static prefix 30');
    fireEvent.click(provenanceButton);
    expect(container.textContent).toContain('Main Prompt');
    expect(container.textContent).toContain('Template @INJECT: boss_aura');

    const wiButton = view.getByRole('button', { name: /WorldInfo retrieval 1/u });
    fireEvent.click(wiButton);
    expect(container.textContent).toContain('Lore#42');
    expect(container.textContent).toContain('greenLight + graph');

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

test('a comparison lists what differs from the request before, and the base can be changed', async () => {
    const previewOf = (style: string, temperature: number): RequestPreview => ({
        source: 'custom',
        model: 'model-x',
        endpoint: 'https://api.example.com/v1/chat/completions',
        requestRaw: '{}',
        requestReadable: '',
        view: {
            request: {
                kind: 'chat',
                system: [],
                messages: [
                    { role: 'system', parts: [text('You are a narrator.')] },
                    { role: 'user', parts: [text('Open the door.')] },
                    { role: 'system', parts: [text(style)] },
                ],
                tools: [],
                parameters: [{ key: 'temperature', path: '/temperature', value: temperature }],
            },
        },
        provenance: {
            staticPrefixEndIndex: 1,
            historyEndIndex: 2,
            totalTokens: 22,
            staticPrefixTokens: 10,
            historyTokens: 4,
            ephemeralTailTokens: 8,
            pieces: [
                { segment: 'staticPrefix', sourceKind: 'preset', identifier: 'main', label: 'Main Prompt', tokens: 10, cachePinned: true, messageIndex: 0 },
                { segment: 'history', sourceKind: 'chat', identifier: 'chat:0', label: 'Message #0', tokens: 4, cachePinned: true, messageIndex: 1 },
                { segment: 'ephemeralTail', sourceKind: 'preset', identifier: 'style', label: 'Style', tokens: 8, cachePinned: false, messageIndex: 2 },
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
