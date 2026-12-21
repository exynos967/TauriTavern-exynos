import { act, render, waitFor } from '@testing-library/react';
import { afterEach, expect, test } from '@rstest/core';

import {
    TavernHelperSandboxFrame,
    type TavernHelperViolation,
} from './TavernHelperSandboxFrame';

function createMockTavernHelperBridge() {
    const vars: Record<string, unknown> = { hp: 100 };
    const stoppedIds: string[] = [];
    const emittedEvents: Array<{ type: string; args: unknown[] }> = [];
    const subscribers = new Map<string, Set<(evt: { type: TauriTavernHelperEventType; args: unknown[] }) => void>>();

    function emitEvent(type: TauriTavernHelperEventType, ...args: unknown[]) {
        emittedEvents.push({ type, args });
        for (const key of [type, '*']) {
            const set = subscribers.get(key);
            if (!set) continue;
            for (const fn of Array.from(set)) fn({ type, args });
        }
    }

    const bridge: TauriTavernHelperApi = {
        getVariables: () => Promise.resolve({ scope: 'chat', variables: { ...vars }, stateId: 'st-1' }),
        replaceVariables: (_ctx, next) => {
            for (const k of Object.keys(vars)) delete vars[k];
            Object.assign(vars, next);
            return Promise.resolve({ scope: 'chat', variables: { ...vars }, stateId: 'st-2' });
        },
        insertOrAssignVariables: (_ctx, patch, option) => {
            const scope = option?.scope ?? 'chat';
            if (scope === 'chat') {
                Object.assign(vars, patch);
                emitEvent('VARIABLES_UPDATED', { ...vars }, 'chat');
                return Promise.resolve({ scope: 'chat', variables: { ...vars }, stateId: 'st-3' });
            }
            emitEvent('VARIABLES_UPDATED', { ...patch }, scope);
            return Promise.resolve({ scope, variables: { ...patch } });
        },
        deleteVariable: (_ctx, path) => { delete vars[path]; return Promise.resolve({ scope: 'chat', variables: { ...vars }, stateId: 'st-4' }); },
        getLorebookNames: () => Promise.resolve(['Chronicle']),
        getCharLorebooks: () => Promise.resolve({ primary: 'Chronicle', additional: [] }),
        getCurrentCharPrimaryLorebook: () => Promise.resolve('Chronicle'),
        getLorebookEntries: () => Promise.resolve([{ uid: 1, comment: 'Vault', content: 'Silver key' }]),
        setLorebookEntries: () => Promise.resolve([]),
        createLorebookEntries: () => Promise.resolve([]),
        deleteLorebookEntries: () => Promise.resolve({ deleted: 1 }),
        getChatMessages: () => Promise.resolve([]),
        setChatMessages: () => Promise.resolve([]),
        createChatMessages: () => Promise.resolve([]),
        deleteChatMessages: () => Promise.resolve({ deleted: 0 }),
        getLastMessageId: () => Promise.resolve(0),
        getTavernRegexes: () => Promise.resolve([]),
        replaceTavernRegexes: () => Promise.resolve([]),
        formatAsTavernRegexedString: (_ctx, req) => Promise.resolve(req.text),
        generate: (_ctx, config, onStreamToken) => {
            const genId = typeof config?.generationId === 'string' ? config.generationId : 'gen_1';
            onStreamToken?.({ generationId: genId, token: 'Hel', fullText: 'Hel' });
            emitEvent('STREAM_TOKEN_RECEIVED', 'Hel', genId, 'Hel');
            onStreamToken?.({ generationId: genId, token: 'lo', fullText: 'Hello' });
            emitEvent('STREAM_TOKEN_RECEIVED', 'Hello', genId, 'lo');
            return Promise.resolve({ generationId: genId, text: 'Hello' });
        },
        generateRaw: (_ctx, config) => Promise.resolve({ generationId: typeof config?.generationId === 'string' ? config.generationId : 'raw_1', text: 'RawReply' }),
        stopGenerationById: (id) => { stoppedIds.push(id); return Promise.resolve({ stoppedIds: [id] }); },
        stopAllGeneration: () => Promise.resolve({ stoppedIds: [...stoppedIds] }),
        getContextSnapshot: () => Promise.resolve({ chat: [], characters: [{ name: 'Alice' }], characterId: 'Alice', groupId: null, name1: 'Traveler', name2: 'Alice', chatId: 'chat-1', chatMetadata: {}, variables: { ...vars } }),
        substituteParams: (_ctx, text) => Promise.resolve(text.replaceAll('{{char}}', 'Alice')),
        triggerSlash: (_ctx, command) => Promise.resolve({ pipe: `ran:${command}`, echoes: [], mutatedChat: false, mutatedVariables: false, mutatedWorldInfo: false, triggerRequested: false }),
        emitEvent,
        subscribeEvents: (type, handler) => {
            let set = subscribers.get(type);
            if (!set) { set = new Set(); subscribers.set(type, set); }
            set.add(handler);
            return () => { set.delete(handler); };
        },
    };

    return { bridge, vars, stoppedIds, emittedEvents };
}

const cleanups: Array<() => void> = [];
afterEach(() => {
    for (const fn of cleanups.splice(0)) fn();
});

test('mounts opaque-origin iframe without allow-same-origin and completes MessagePort RPCs & streaming once', async () => {
    const { bridge, vars, stoppedIds, emittedEvents } = createMockTavernHelperBridge();
    const violations: TavernHelperViolation[] = [];
    const results: string[] = [];

    const html = `
        <div id="out">boot</div>
        <script>
        (async function () {
            const origin = window.origin;
            const before = await TavernHelper.getVariables();
            await TavernHelper.insertOrAssignVariables({ hp: 75 });
            const books = await TavernHelper.getLorebookNames();
            const slash = await TavernHelper.triggerSlash('/getvar hp');
            let streamEventCount = 0;
            TavernHelper.eventOn(TavernHelper.events.STREAM_TOKEN_RECEIVED, () => { streamEventCount += 1; });
            const chunks = [];
            const text = await TavernHelper.generate({
                generationId: 'g_card_1',
                should_stream: true,
                onStream: (tok) => chunks.push(tok),
            });
            await TavernHelper.stopGenerationById('g_card_1');
            const ctx = SillyTavern.getContext();
            await TavernHelper.eventEmit('MESSAGE_UPDATED', JSON.stringify({
                origin,
                beforeHp: before.hp,
                books,
                slashPipe: slash.pipe,
                chunks,
                text,
                streamEventCount,
                name2: ctx.name2,
            }));
        })();
        </script>
    `;

    const rendered = render(
        <TavernHelperSandboxFrame
            html={html}
            bridge={bridge}
            context={{ characterName: 'Alice' }}
            initialContext={{ name1: 'Traveler', name2: 'Alice' }}
            onViolation={(v) => violations.push(v)}
        />,
    );
    cleanups.push(() => rendered.unmount());

    const iframe = rendered.container.querySelector('iframe');
    expect(iframe).not.toBeNull();
    const sandboxAttr = iframe?.getAttribute('sandbox') ?? '';
    expect(sandboxAttr).toContain('allow-scripts');
    expect(sandboxAttr).toContain('allow-forms');
    expect(sandboxAttr).toContain('allow-modals');
    expect(sandboxAttr).not.toContain('allow-same-origin');
    expect(iframe?.getAttribute('referrerpolicy')).toBe('no-referrer');

    await waitFor(() => {
        const msg = emittedEvents.find((e) => e.type === 'MESSAGE_UPDATED');
        expect(msg).toBeDefined();
        const raw = msg?.args[0];
        results.push(typeof raw === 'string' ? raw : '');
    }, { timeout: 5000 });

    const payload = JSON.parse(results[0]!) as {
        origin: string;
        beforeHp: number;
        books: string[];
        slashPipe: string;
        chunks: string[];
        text: string;
        streamEventCount: number;
        name2: string;
    };
    expect(payload.origin).toBe('null');
    expect(payload.beforeHp).toBe(100);
    expect(vars['hp']).toBe(75);
    expect(payload.books).toEqual(['Chronicle']);
    expect(payload.slashPipe).toBe('ran:/getvar hp');
    expect(payload.chunks).toEqual(['Hel', 'lo']);
    expect(payload.text).toBe('Hello');
    expect(payload.streamEventCount).toBe(2);
    expect(payload.name2).toBe('Alice');
    expect(stoppedIds).toEqual(['g_card_1']);
    expect(violations).toEqual([]);
});

test('fails fast with diagnostic banner on host DOM escape and unsupported SillyTavern.getContext() member', async () => {
    const { bridge } = createMockTavernHelperBridge();
    const violations: TavernHelperViolation[] = [];

    const html = `
        <script>
        (function () {
            try {
                // 1. Unsupported context member must throw UnsupportedContextMemberError and report violation.
                void SillyTavern.getContext().extensionSettings;
            } catch (e) {
                if (e.name !== 'UnsupportedContextMemberError') throw e;
            }
            try {
                // 2. Passing DOM node to callGenericPopup must fail fast with TavernHelperSandboxViolationError.
                SillyTavern.getContext().callGenericPopup(document.createElement('div'));
            } catch (e) {
                if (e.name !== 'TavernHelperSandboxViolationError') throw e;
            }
            // 3. Direct window.parent.document escape attempt triggers cross-origin SecurityError -> violation banner.
            setTimeout(() => { void window.parent.document.body; }, 0);
        })();
        </script>
    `;

    const rendered = render(
        <TavernHelperSandboxFrame
            html={html}
            bridge={bridge}
            onViolation={(v) => violations.push(v)}
        />,
    );
    cleanups.push(() => rendered.unmount());

    await waitFor(() => {
        expect(violations.some((v) => v.code === 'UNSUPPORTED_CONTEXT_MEMBER')).toBe(true);
        expect(violations.some((v) => v.code === 'TAVERN_HELPER_SANDBOX_VIOLATION')).toBe(true);
    }, { timeout: 5000 });

    const banner = rendered.container.querySelector('[role="alert"]');
    expect(banner).not.toBeNull();
    expect(banner?.textContent ?? '').toContain('TAVERN_HELPER_SANDBOX_VIOLATION');
});

test('preserves placeholder height when revoked by RuntimeAdmission and rebuilds cleanly on re-grant', async () => {
    const { bridge, emittedEvents } = createMockTavernHelperBridge();
    const html = `
        <div style="height: 220px;">card body</div>
        <script>
        TavernHelper.eventEmit('MESSAGE_RECEIVED', 'mounted');
        </script>
    `;

    const rendered = render(
        <TavernHelperSandboxFrame html={html} active={true} minHeight={180} bridge={bridge} />,
    );
    cleanups.push(() => rendered.unmount());

    await waitFor(() => {
        expect(emittedEvents.filter((e) => e.type === 'MESSAGE_RECEIVED').length).toBe(1);
    }, { timeout: 5000 });

    act(() => {
        rendered.rerender(
            <TavernHelperSandboxFrame html={html} active={false} minHeight={180} bridge={bridge} />,
        );
    });

    expect(rendered.container.querySelector('iframe')).toBeNull();
    const placeholder = rendered.container.querySelector<HTMLElement>('[data-tt-sandbox-state="revoked"]');
    expect(placeholder).not.toBeNull();
    expect(Number.parseInt(placeholder?.style.minHeight ?? '0', 10)).toBeGreaterThanOrEqual(180);

    act(() => {
        rendered.rerender(
            <TavernHelperSandboxFrame html={html} active={true} minHeight={180} bridge={bridge} />,
        );
    });

    await waitFor(() => {
        expect(emittedEvents.filter((e) => e.type === 'MESSAGE_RECEIVED').length).toBe(2);
    }, { timeout: 5000 });
    expect(rendered.container.querySelector('iframe')).not.toBeNull();
});

test('freezes thin SillyTavern.getContext() snapshot against nested mutation and wires saveChat/saveMetadata without fake success', async () => {
    const { bridge, emittedEvents } = createMockTavernHelperBridge();
    const saveCalls: string[] = [];
    const violations: TavernHelperViolation[] = [];

    bridge.getContextSnapshot = () => Promise.resolve({
        chat: [{ mes: 'original floor text', extra: { note: 'keep' } }],
        characters: [{ name: 'Alice' }],
        characterId: 'Alice',
        groupId: null,
        name1: 'Traveler',
        name2: 'Alice',
        chatId: 'chat-1',
        chatMetadata: { nested: { flag: 'clean' } },
        variables: { hp: 100, stats: { level: 3 } },
    });

    const html = `
        <script>
        // Intentionally sloppy mode to verify mutations throw even outside strict mode.
        (async function () {
            const ctx = SillyTavern.getContext();
            const blocked = [];
            // Wait for context_sync to hydrate nested fields from Rust snapshot.
            const deadline = Date.now() + 3000;
            while (ctx.chat.length === 0 && Date.now() < deadline) {
                await new Promise((r) => setTimeout(r, 10));
            }
            const tryMutate = (label, fn) => {
                try { fn(); } catch (err) { blocked.push(label + ':' + err.name); }
            };
            tryMutate('varTop', () => { ctx.variables.hp = 999; });
            tryMutate('varNested', () => { ctx.variables.stats.level = 99; });
            tryMutate('metaNested', () => { ctx.chatMetadata.nested.flag = 'dirty'; });
            tryMutate('chatItem', () => { ctx.chat[0].mes = 'tampered'; });
            tryMutate('ctxRootSet', () => { ctx.extensionSettings = {}; });
            tryMutate('ctxRootName', () => { ctx.name1 = 'Hacked'; });
            tryMutate('ctxRootDelete', () => { delete ctx.saveChat; });
            tryMutate('ctxUnsupportedAfterSet', () => { void ctx.extensionSettings; });

            // Global-scoped VARIABLES_UPDATED must NOT overwrite chat-scoped ctx.variables.
            await TavernHelper.insertOrAssignVariables({ theme: 'dark' }, { type: 'global' });

            // Wired saveChat succeeds; wired saveMetadata failure propagates.
            const saveChatOk = await ctx.saveChat();
            let saveMetaErr = '';
            try {
                await ctx.saveMetadata();
            } catch (err) {
                saveMetaErr = String(err.message || err);
            }

            await TavernHelper.eventEmit('MESSAGE_UPDATED', JSON.stringify({
                blocked,
                hpAfter: SillyTavern.getContext().variables.hp,
                levelAfter: SillyTavern.getContext().variables.stats.level,
                metaAfter: SillyTavern.getContext().chatMetadata.nested.flag,
                mesAfter: SillyTavern.getContext().chat[0].mes,
                saveChatOk,
                saveMetaErr,
            }));
        })();
        </script>
    `;

    const rendered = render(
        <TavernHelperSandboxFrame
            html={html}
            bridge={bridge}
            context={{
                chatRef: { kind: 'character', characterId: 'Alice', fileName: 'chat-1.jsonl' },
                characterName: 'Alice',
            }}
            onSaveChat={() => {
                saveCalls.push('saveChat');
                return Promise.resolve();
            }}
            onSaveMetadata={() => {
                saveCalls.push('saveMetadata');
                return Promise.reject(new Error('header persistence failed'));
            }}
            onViolation={(v) => violations.push(v)}
        />,
    );
    cleanups.push(() => rendered.unmount());

    let rawResult = '';
    await waitFor(() => {
        const msg = emittedEvents.find((e) => e.type === 'MESSAGE_UPDATED');
        expect(msg).toBeDefined();
        const firstArg = msg?.args[0];
        rawResult = typeof firstArg === 'string' ? firstArg : '';
    }, { timeout: 5000 });

    const parsed = JSON.parse(rawResult) as {
        blocked: string[];
        hpAfter: number;
        levelAfter: number;
        metaAfter: string;
        mesAfter: string;
        saveChatOk: boolean;
        saveMetaErr: string;
    };
    expect(parsed.blocked).toEqual([
        'varTop:TavernHelperSandboxViolationError',
        'varNested:TavernHelperSandboxViolationError',
        'metaNested:TavernHelperSandboxViolationError',
        'chatItem:TavernHelperSandboxViolationError',
        'ctxRootSet:TavernHelperSandboxViolationError',
        'ctxRootName:TavernHelperSandboxViolationError',
        'ctxRootDelete:TavernHelperSandboxViolationError',
        'ctxUnsupportedAfterSet:UnsupportedContextMemberError',
    ]);
    expect(parsed.hpAfter).toBe(100);
    expect(parsed.levelAfter).toBe(3);
    expect(parsed.metaAfter).toBe('clean');
    expect(parsed.mesAfter).toBe('original floor text');
    expect(parsed.saveChatOk).toBe(true);
    expect(parsed.saveMetaErr).toContain('header persistence failed');
    expect(saveCalls).toEqual(['saveChat', 'saveMetadata']);
    expect(violations.length).toBeGreaterThanOrEqual(4);

    // Unwired saveChat must fail fast with TavernHelperSandboxViolationError rather than returning true.
    const unwiredViolations: TavernHelperViolation[] = [];
    const unwiredEvents = createMockTavernHelperBridge();
    const unwiredHtml = `
        <script>
        (async function () {
            let errName = '';
            try {
                await SillyTavern.getContext().saveChat();
            } catch (err) {
                errName = String(err.name || '');
            }
            await TavernHelper.eventEmit('MESSAGE_UPDATED', errName);
        })();
        </script>
    `;
    const unwiredRendered = render(
        <TavernHelperSandboxFrame
            html={unwiredHtml}
            bridge={unwiredEvents.bridge}
            onViolation={(v) => unwiredViolations.push(v)}
        />,
    );
    cleanups.push(() => unwiredRendered.unmount());

    await waitFor(() => {
        const msg = unwiredEvents.emittedEvents.find((e) => e.type === 'MESSAGE_UPDATED');
        expect(msg?.args[0]).toBe('TavernHelperSandboxViolationError');
    }, { timeout: 5000 });
    expect(unwiredViolations.some((v) => v.operation === 'saveChat')).toBe(true);
});

test('drops stale context_sync snapshots and keeps committed mutations successful when sync fails', async () => {
    const { bridge, emittedEvents } = createMockTavernHelperBridge();
    const violations: TavernHelperViolation[] = [];
    let snapshotCall = 0;
    let createCalls = 0;
    let slashCalls = 0;
    const makeSnapshot = (mes: string) => ({
        chat: [{ mes }], characters: [{ name: 'Alice' }], characterId: 'Alice', groupId: null,
        name1: 'Traveler', name2: 'Alice', chatId: 'chat-order', chatMetadata: {}, variables: { hp: 100 },
    });
    let releaseStaleSnapshot: ((snap: ReturnType<typeof makeSnapshot>) => void) | null = null;

    bridge.createChatMessages = (_ctx, messages) => {
        createCalls += 1;
        return Promise.resolve(messages.map((m, idx) => ({ messageId: createCalls * 10 + idx, message: m.message })));
    };
    bridge.triggerSlash = () => {
        slashCalls += 1;
        return Promise.resolve({
            pipe: 'sent-42', echoes: [], mutatedChat: true,
            mutatedVariables: false, mutatedWorldInfo: false, triggerRequested: false,
        });
    };
    bridge.getContextSnapshot = () => {
        snapshotCall += 1;
        if (snapshotCall === 1) return Promise.resolve(makeSnapshot('initial-v0'));
        if (snapshotCall === 2) return new Promise((resolve) => { releaseStaleSnapshot = resolve; });
        if (snapshotCall === 3) {
            queueMicrotask(() => releaseStaleSnapshot?.(makeSnapshot('stale-v1')));
            return Promise.resolve(makeSnapshot('fresh-v2'));
        }
        return Promise.reject(new Error('corrupt chat payload'));
    };

    const html = `
        <script>
        (async function () {
            const ctx = SillyTavern.getContext();
            const deadline = Date.now() + 3000;
            while (ctx.chat.length === 0 && Date.now() < deadline) await new Promise((r) => setTimeout(r, 10));
            const p1 = TavernHelper.createChatMessages([{ role: 'user', message: 'm1' }]);
            const p2 = TavernHelper.createChatMessages([{ role: 'user', message: 'm2' }]);
            await Promise.all([p1, p2]);
            const afterOrder = SillyTavern.getContext().chat[0]?.mes ?? '';
            const created = await TavernHelper.createChatMessages([{ role: 'user', message: 'm3' }]);
            const slash = await TavernHelper.triggerSlash('/send hi');
            await TavernHelper.eventEmit('MESSAGE_UPDATED', JSON.stringify({
                afterOrder, createdId: created[0]?.messageId ?? -1, slashPipe: slash.pipe,
            }));
        })();
        </script>
    `;

    const rendered = render(
        <TavernHelperSandboxFrame
            html={html}
            bridge={bridge}
            context={{ chatRef: { kind: 'character', characterId: 'Alice', fileName: 'chat-order.jsonl' }, characterName: 'Alice' }}
            onViolation={(v) => violations.push(v)}
        />,
    );
    cleanups.push(() => rendered.unmount());

    let rawResult = '';
    await waitFor(() => {
        const msg = emittedEvents.find((e) => e.type === 'MESSAGE_UPDATED');
        expect(msg).toBeDefined();
        const firstArg = msg?.args[0];
        rawResult = typeof firstArg === 'string' ? firstArg : '';
    }, { timeout: 5000 });

    const parsed = JSON.parse(rawResult) as { afterOrder: string; createdId: number; slashPipe: string };
    expect(parsed.afterOrder).toBe('fresh-v2');
    expect(parsed.createdId).toBe(30);
    expect(parsed.slashPipe).toBe('sent-42');
    expect(createCalls).toBe(3);
    expect(slashCalls).toBe(1);
    expect(violations.filter((v) => v.code === 'TAVERN_HELPER_CONTEXT_SYNC_FAILED').length).toBe(2);
    expect(rendered.container.querySelector('[role="alert"]')?.textContent ?? '').toContain('TAVERN_HELPER_CONTEXT_SYNC_FAILED');
});
