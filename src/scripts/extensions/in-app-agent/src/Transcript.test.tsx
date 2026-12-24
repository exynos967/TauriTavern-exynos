import '../style.css';
import { act, fireEvent, render, screen } from '@testing-library/react';
import { expect, test } from '@rstest/core';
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
        sessions: [{ id: 'session', title: 'Test conversation', createdAt: '2026-09-22T12:00:00Z', lastUsedAt: null }],
    };
    const controller: AssistantController = {
        getSnapshot: () => snapshot, subscribe: () => () => {},
        initialize: () => Promise.resolve(), saveProfile: () => Promise.resolve(),
        send: () => Promise.resolve({ runId: 'run', sessionId: 'session', status: 'calling_model', createdAt: '' }),
        compact: () => Promise.resolve({ runId: 'run', sessionId: 'session', status: 'calling_model', createdAt: '' }),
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
    const ui = () => <Transcript snapshot={h.snapshot} controller={h.controller} actions={h.actions} visible />;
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
