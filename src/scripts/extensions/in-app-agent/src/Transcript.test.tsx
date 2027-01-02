import '../style.css';
import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { expect, rs, test } from '@rstest/core';
import { modelBindingFromTarget } from '../../../tauritavern/agent/model-target-llm-connection.js';
import { Transcript } from './Transcript';
import { createAssistantProfile } from './profile';
import type { AssistantSnapshot } from './controller';
import type { AssistantActions, AssistantController, ModelTarget } from './host';

const model: ModelTarget = {
    kind: 'tauritavern.modelTarget', mode: 'cc', id: 'test', name: 'Test model', api: 'deepseek', model: 'test-model',
    secretRef: { key: 'api_key_deepseek', id: 'secret' },
};

function createHarness() {
    const profile = createAssistantProfile();
    profile.model = modelBindingFromTarget(model);
    let snapshot: AssistantSnapshot = {
        initialized: true, profile, profileSaved: true, busy: false, error: null,
        sessionId: 'session', messages: [], nextBeforeSeq: null, run: null, events: [], responses: [],
        loading: false, draft: '', activeRun: null, startingSessionId: undefined,
        sessions: [{ id: 'session', title: 'Test conversation', createdAt: '2026-09-22T12:00:00Z', lastUsedAt: null, forkedFrom: null }],
    };
    const controller: AssistantController = {
        getSnapshot: () => snapshot, subscribe: () => () => {},
        initialize: () => Promise.resolve(), saveProfile: () => Promise.resolve(),
        send: () => Promise.resolve({ runId: 'run', sessionId: 'session', status: 'calling_model', createdAt: '' }),
        editMessage: () => Promise.resolve({ runId: 'run', sessionId: 'session', status: 'calling_model', createdAt: '' }),
        compact: () => Promise.resolve({ runId: 'run', sessionId: 'session', status: 'calling_model', createdAt: '' }),
        forkSession: () => Promise.resolve(),
        selectSession: () => Promise.resolve(), newSession: () => Promise.resolve(),
        setDraft: () => {}, refreshSessions: () => Promise.resolve(),
        renameSession: () => Promise.resolve(), deleteSession: () => Promise.resolve(),
        cancel: () => Promise.resolve(), refresh: () => Promise.resolve(),
        loadOlder: () => Promise.resolve(), dispose: () => {},
    };
    const actions: AssistantActions = {
        skill: { isDirectoryImportAvailable: () => true } as TauriTavernSkillApi,
        models: { getSnapshot: () => [model], subscribe: () => () => {} },
        supportsReasoningEffort: () => true, presetReasoningEffort: () => 'auto',
        presetContext: () => ({ context: 128_000, reply: 32_768 }), setPresetContext: () => Promise.resolve(),
        contentWidthPercent: 100, saveContentWidth: () => Promise.resolve(),
        copy: () => Promise.resolve(), openLink: () => Promise.resolve(), markdown: text => text,
        isMobile: () => true, shouldSendOnEnter: () => true, isMobileHost: () => false,
        loadOptions: () => Promise.resolve({ presets: ['Agent'], tools: [], diagnostics: [], skills: [] }),
        readImage: () => Promise.reject(new Error('No image result')),
        readResult: () => Promise.reject(new Error('No external result')),
        openConnections: () => {}, confirmDeleteSession: () => Promise.resolve(true),
    };
    return {
        controller, actions,
        get snapshot() { return snapshot; },
        publish(patch: Partial<AssistantSnapshot>) { snapshot = { ...snapshot, ...patch }; },
    };
}

const nextFrame = () => new Promise<void>(resolve => requestAnimationFrame(() => resolve()));

test('stale resize scroll anchor does not pull a scrolled reader back on a later snapshot update', async () => {
    const h = createHarness();
    const list: TauriTavernAgentSessionMessage[] = [];
    for (let r = 0; r < 30; r += 1) {
        list.push(
            { seq: r * 2 + 1, runId: `run-${r}`, createdAt: '', message: { role: 'user', providerMetadata: null, parts: [{ type: 'text', text: `Prompt ${r}` }] } },
            { seq: r * 2 + 2, runId: `run-${r}`, createdAt: '', message: { role: 'assistant', providerMetadata: null, parts: [{ type: 'text', text: `Answer ${r}\n\n${'Line detail '.repeat(25)}` }] } },
        );
    }
    h.publish({ messages: list, nextBeforeSeq: null });
    const container = document.createElement('div');
    container.className = 'ttia-root ttia-history-area';
    container.style.height = '240px';
    document.body.append(container);
    const ui = () => <Transcript snapshot={h.snapshot} controller={h.controller} actions={h.actions} composer={{ current: null }} modelReady visible />;
    const view = render(ui(), { container });
    const root = screen.getByRole('region', { name: 'Conversation' });

    try {
        await act(async () => { await nextFrame(); await nextFrame(); });

        // Scroll away from the bottom (leaving following=false).
        await act(async () => {
            root.scrollTop = Math.max(0, root.scrollTop - 300);
            fireEvent.scroll(root);
            await nextFrame();
            await nextFrame();
        });
        expect(screen.queryByRole('button', { name: 'Back to latest' })).not.toBeNull();

        // Grow a mounted run without changing the virtual slice so ResizeObserver updates runHeights.
        const mountedRuns = [...view.container.querySelectorAll<HTMLElement>('.ttia-run[data-run-id]')];
        const lastMounted = mountedRuns.at(-1)!;
        await act(async () => {
            lastMounted.style.paddingBottom = '48px';
            await nextFrame();
            await nextFrame();
        });

        // Reader scrolls slightly further up without crossing a virtual window slice boundary.
        const readerScrollTop = Math.max(0, root.scrollTop - 60);
        await act(async () => {
            root.scrollTop = readerScrollTop;
            fireEvent.scroll(root);
            await nextFrame();
        });
        const beforeSnapshotUpdate = root.scrollTop;
        expect(Math.abs(beforeSnapshotUpdate - readerScrollTop)).toBeLessThan(2);

        // A later live response snapshot arrives; the reader must stay at their scrolled position.
        await act(async () => {
            h.publish({
                run: { runId: 'run-29', active: true, status: 'calling_model' },
                responses: [{ invocationId: 'root', invocationExitPolicy: 'reply_allowed', round: 2, attempt: 1, text: 'Streaming update', reasoning: '', toolIds: [] }],
            });
            view.rerender(ui());
            await nextFrame();
        });
        expect(Math.abs(root.scrollTop - beforeSnapshotUpdate)).toBeLessThan(2);
    } finally {
        view.unmount();
        container.remove();
    }
});

test('dimming of runs after an edited message persists when the edited run scrolls above the virtualized window', async () => {
    const h = createHarness();
    const forkSession = rs.spyOn(h.controller, 'forkSession');
    const list: TauriTavernAgentSessionMessage[] = [];
    for (let r = 0; r < 30; r += 1) {
        list.push(
            { seq: r * 2 + 1, runId: `run-${r}`, createdAt: '', message: { role: 'user', providerMetadata: null, parts: [{ type: 'text', text: `Prompt ${r}` }] } },
            { seq: r * 2 + 2, runId: `run-${r}`, createdAt: '', message: { role: 'assistant', providerMetadata: null, parts: [{ type: 'text', text: `Answer ${r}\n\n${'Line detail '.repeat(20)}` }] } },
        );
    }
    h.publish({ messages: list, nextBeforeSeq: null });
    const container = document.createElement('div');
    container.className = 'ttia-root ttia-history-area';
    container.style.height = '240px';
    document.body.append(container);
    const ui = () => <Transcript snapshot={h.snapshot} controller={h.controller} actions={h.actions} composer={{ current: null }} modelReady visible />;
    const view = render(ui(), { container });
    const root = screen.getByRole('region', { name: 'Conversation' });

    try {
        await act(async () => { await nextFrame(); await nextFrame(); });

        // Scroll to the top so run-0 is mounted and run-29 is virtualized out.
        await act(async () => {
            root.scrollTop = 0;
            fireEvent.scroll(root);
            await nextFrame();
            await nextFrame();
        });
        const firstRun = view.container.querySelector<HTMLElement>('.ttia-run[data-run-id="run-0"]');
        expect(firstRun).not.toBeNull();
        expect(view.container.querySelector('.ttia-run[data-run-id="run-29"]')).toBeNull();

        // Click fork-here on run-0's final assistant message (seq 2 -> beforeSeq 3).
        const forkButton = firstRun!.querySelector<HTMLButtonElement>('button[aria-label="Fork from here"]');
        expect(forkButton).not.toBeNull();
        fireEvent.click(forkButton!);
        expect(forkSession).toHaveBeenCalledWith('session', 3);

        // Enter edit mode on run-0.
        const editButton = firstRun!.querySelector<HTMLButtonElement>('button[aria-label="Edit"]');
        expect(editButton).not.toBeNull();
        fireEvent.click(editButton!);
        expect(firstRun!.classList.contains('is-editing')).toBe(true);
        const secondRun = view.container.querySelector<HTMLElement>('.ttia-run[data-run-id="run-1"]');
        expect(secondRun?.classList.contains('is-after-editing')).toBe(true);
        for (const animation of secondRun!.getAnimations()) animation.finish();
        expect(getComputedStyle(secondRun!).opacity).toBe('0.4');

        // Scroll to the bottom so run-0 is unmounted above windowSlice.start.
        await act(async () => {
            root.scrollTop = root.scrollHeight;
            fireEvent.scroll(root);
            await nextFrame();
            await nextFrame();
        });
        expect(view.container.querySelector('.ttia-run[data-run-id="run-0"]')).toBeNull();
        expect(view.container.querySelector('.ttia-run.is-editing')).toBeNull();

        const lastRun = view.container.querySelector<HTMLElement>('.ttia-run[data-run-id="run-29"]');
        expect(lastRun).not.toBeNull();
        expect(lastRun!.classList.contains('is-after-editing')).toBe(true);
        expect(getComputedStyle(lastRun!).opacity).toBe('0.4');
    } finally {
        view.unmount();
        container.remove();
    }
});

function deferred<T>() {
    let resolve!: (value: T) => void;
    const promise = new Promise<T>(done => { resolve = done; });
    return { promise, resolve };
}

function renderVirtualizedTranscript(h: ReturnType<typeof createHarness>, composer: HTMLTextAreaElement | null = null) {
    const container = document.createElement('div');
    container.className = 'ttia-root ttia-history-area';
    container.style.height = '240px';
    document.body.append(container);
    const ui = () => <Transcript snapshot={h.snapshot} controller={h.controller} actions={h.actions} composer={{ current: composer }} modelReady visible />;
    const view = render(ui(), { container });
    const root = screen.getByRole('region', { name: 'Conversation' });
    return { container, root, rerender: () => view.rerender(ui()), unmount: () => view.unmount() };
}

test('multi-page transcript caps mounted run DOM and preserves scroll anchor on loadOlder', async () => {
    const h = createHarness();
    const makeRuns = (startRun: number, count: number): TauriTavernAgentSessionMessage[] => {
        const list: TauriTavernAgentSessionMessage[] = [];
        for (let r = startRun; r < startRun + count; r += 1) {
            const baseSeq = r * 4;
            list.push(
                { seq: baseSeq + 1, runId: `run-${r}`, createdAt: '', message: { role: 'user', providerMetadata: null, parts: [{ type: 'text', text: `User ${r}` }] } },
                { seq: baseSeq + 2, runId: `run-${r}`, createdAt: '', message: { role: 'assistant', providerMetadata: null, parts: [{ type: 'text', text: `Work A ${r}` }] } },
                { seq: baseSeq + 3, runId: `run-${r}`, createdAt: '', message: { role: 'assistant', providerMetadata: null, parts: [{ type: 'text', text: `Work B ${r}` }] } },
                { seq: baseSeq + 4, runId: `run-${r}`, createdAt: '', message: { role: 'assistant', providerMetadata: null, parts: [{ type: 'text', text: `Reply ${r}` }] } },
            );
        }
        return list;
    };

    const page = deferred<void>();
    h.controller.loadOlder = () => page.promise;
    h.publish({ messages: makeRuns(30, 30), nextBeforeSeq: 121 });
    const view = renderVirtualizedTranscript(h);
    const { root } = view;

    try {
        const initialMountedRuns = view.container.querySelectorAll('.ttia-run').length;
        expect(initialMountedRuns).toBeLessThanOrEqual(20);
        expect(initialMountedRuns).toBeGreaterThan(0);
        expect(view.container.querySelector('.ttia-virtual-spacer')).not.toBeNull();

        root.scrollTop = 0;
        fireEvent.scroll(root);
        const anchorRow = view.container.querySelector<HTMLElement>('[data-message-seq="121"]');
        expect(anchorRow).not.toBeNull();
        const beforeOffset = anchorRow!.getBoundingClientRect().top - root.getBoundingClientRect().top;

        fireEvent.click(screen.getByRole('button', { name: 'Load earlier messages' }));
        h.publish({ messages: [...makeRuns(0, 30), ...h.snapshot.messages], nextBeforeSeq: null });
        view.rerender();
        await act(async () => { page.resolve(); await page.promise; });

        const afterMountedRuns = view.container.querySelectorAll('.ttia-run').length;
        expect(afterMountedRuns).toBeLessThanOrEqual(20);
        const firstMountedSeq = Number(view.container.querySelector<HTMLElement>('[data-message-seq]')?.dataset.messageSeq);
        expect(firstMountedSeq).toBeLessThan(121);

        const movedAnchor = view.container.querySelector<HTMLElement>('[data-message-seq="121"]');
        expect(movedAnchor).not.toBeNull();
        const afterOffset = movedAnchor!.getBoundingClientRect().top - root.getBoundingClientRect().top;
        expect(Math.abs(afterOffset - beforeOffset)).toBeLessThan(2);
    } finally {
        view.unmount();
        view.container.remove();
    }
});

test('small incremental scrolling across virtualized runs preserves anchor, flex gap geometry, and never snaps back to bottom', async () => {
    const h = createHarness();
    const list: TauriTavernAgentSessionMessage[] = [];
    for (let r = 0; r < 30; r += 1) {
        const padding = r % 3 === 0 ? '\n\nExtra detail line '.repeat(5) : '';
        list.push(
            { seq: r * 2 + 1, runId: `run-${r}`, createdAt: '', message: { role: 'user', providerMetadata: null, parts: [{ type: 'text', text: `Prompt ${r}` }] } },
            { seq: r * 2 + 2, runId: `run-${r}`, createdAt: '', message: { role: 'assistant', providerMetadata: null, parts: [{ type: 'text', text: `Answer ${r}${padding}` }] } },
        );
    }
    h.publish({ messages: list, nextBeforeSeq: null });
    const view = renderVirtualizedTranscript(h);
    const { root } = view;

    try {
        await act(async () => { await nextFrame(); await nextFrame(); });
        expect(root.scrollHeight - root.clientHeight).toBeGreaterThan(1000);
        expect(root.scrollHeight - root.clientHeight - root.scrollTop).toBeLessThan(5);

        await act(async () => {
            root.scrollTop = Math.max(0, root.scrollTop - 50);
            fireEvent.scroll(root);
            await nextFrame();
        });
        expect(root.scrollHeight - root.clientHeight - root.scrollTop).toBeGreaterThanOrEqual(45);
        expect(screen.queryByRole('button', { name: 'Back to latest' })).not.toBeNull();

        const collectVisible = (target: Set<string>) => {
            const rootRect = root.getBoundingClientRect();
            for (const el of view.container.querySelectorAll<HTMLElement>('.ttia-run[data-run-id]')) {
                const rect = el.getBoundingClientRect();
                if (rect.bottom > rootRect.top && rect.top < rootRect.bottom && el.dataset.runId) target.add(el.dataset.runId);
            }
        };
        const seenUp = new Set<string>();
        collectVisible(seenUp);
        for (let guard = 0; guard < 200 && root.scrollTop > 0; guard += 1) {
            await act(async () => { root.scrollTop = Math.max(0, root.scrollTop - 50); fireEvent.scroll(root); await nextFrame(); });
            expect(root.scrollHeight - root.clientHeight - root.scrollTop).toBeGreaterThan(40);
            collectVisible(seenUp);
        }
        expect(root.scrollTop).toBe(0);
        expect(seenUp.size).toBe(30);

        const seenDown = new Set<string>();
        collectVisible(seenDown);
        for (let guard = 0; guard < 200 && root.scrollHeight - root.clientHeight - root.scrollTop >= 40; guard += 1) {
            const maxTop = root.scrollHeight - root.clientHeight;
            await act(async () => { root.scrollTop = Math.min(maxTop, root.scrollTop + 50); fireEvent.scroll(root); await nextFrame(); });
            collectVisible(seenDown);
        }
        expect(root.scrollHeight - root.clientHeight - root.scrollTop).toBeLessThan(40);
        expect(seenDown.has('run-29')).toBe(true);
        expect(screen.queryByRole('button', { name: 'Back to latest' })).toBeNull();
    } finally {
        view.unmount();
        view.container.remove();
    }
});

test('sending a message while scrolled above a virtualized transcript pins to bottom and runs sendFlight cleanly', async () => {
    const h = createHarness();
    const list: TauriTavernAgentSessionMessage[] = [];
    for (let r = 0; r < 30; r += 1) {
        list.push(
            { seq: r * 2 + 1, runId: `run-${r}`, createdAt: '', message: { role: 'user', providerMetadata: null, parts: [{ type: 'text', text: `Prompt ${r}` }] } },
            { seq: r * 2 + 2, runId: `run-${r}`, createdAt: '', message: { role: 'assistant', providerMetadata: null, parts: [{ type: 'text', text: `Answer ${r}\n\n${'Line detail '.repeat(12)}` }] } },
        );
    }
    h.publish({ messages: list, nextBeforeSeq: null, startingSessionId: 'session', draft: '' });
    const composer = document.body.appendChild(document.createElement('textarea'));
    const view = renderVirtualizedTranscript(h, composer);
    const { root } = view;

    try {
        await act(async () => { await nextFrame(); await nextFrame(); });

        // Scroll to the top so run-29 (and future run-30) is outside the mounted window.
        await act(async () => {
            root.scrollTop = 0;
            fireEvent.scroll(root);
            await nextFrame();
            await nextFrame();
        });
        expect(view.container.querySelector('.ttia-run[data-run-id="run-29"]')).toBeNull();
        expect(screen.queryByRole('button', { name: 'Back to latest' })).not.toBeNull();

        // Send a new message while scrolled away from the virtualized tail.
        h.publish({
            messages: [
                ...list,
                { seq: 61, runId: 'run-30', createdAt: '', message: { role: 'user', providerMetadata: null, parts: [{ type: 'text', text: 'Fresh question' }] } },
            ],
            startingSessionId: 'session',
            draft: '',
        });
        view.rerender();

        const bubble = view.container.querySelector<HTMLElement>('[data-message-seq="61"] > .ttia-user-text');
        expect(bubble).not.toBeNull();
        expect(view.container.querySelector('.ttia-flight')?.textContent).toBe('Fresh question');
        expect(getComputedStyle(bubble!).visibility).toBe('hidden');
        await waitFor(() => expect(view.container.querySelector('.ttia-flight')).toBeNull());
        expect(getComputedStyle(bubble!).visibility).toBe('visible');
        expect(root.scrollHeight - root.clientHeight - root.scrollTop).toBeLessThan(2);
        expect(screen.queryByRole('button', { name: 'Back to latest' })).toBeNull();
    } finally {
        view.unmount();
        view.container.remove();
        composer.remove();
    }
});
