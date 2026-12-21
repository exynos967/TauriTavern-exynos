import { cleanup, fireEvent, render, screen, waitFor, within } from '@testing-library/react';
import { afterEach, expect, test } from '@rstest/core';

import { NativeShellApp } from '../NativeShellApp.tsx';
import { createFloorMirrorMemo } from '../components/ChatWorkspace.tsx';
import { createPreviewShellClient } from '../ipc/previewFixture.ts';
import { createNativeShellStore } from '../store/shellStore.ts';
import type { NativeShellClient, NativeShellState } from '../types.ts';

afterEach(() => {
    cleanup();
    delete document.documentElement.dataset.ttTheme;
});

test('NativeShellApp boots 3-column studio, mounts opaque floor sandboxes, creates real persisted branch fork, and handles swipe/send/new chat', async () => {
    const client = createPreviewShellClient();
    render(<NativeShellApp client={client} />);

    await waitFor(() => {
        expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy();
    });

    // Branch DAG & opaque-origin sandbox iframes active on initial load.
    expect(screen.getByRole('region', { name: 'Branch state DAG' }).textContent).toContain('st_clocktower_03');
    const iframes = document.querySelectorAll('iframe[title="TavernHelper sandboxed card"]');
    expect(iframes.length).toBeGreaterThanOrEqual(1);
    for (const frame of Array.from(iframes)) {
        const sandboxAttr = frame.getAttribute('sandbox') ?? '';
        expect(sandboxAttr).toContain('allow-scripts');
        expect(sandboxAttr).not.toContain('allow-same-origin');
    }

    // Swipe navigation advances floor #2 from 1/3 to 2/3 and syncs branch variable route -> 齿轮室线.
    fireEvent.click(screen.getByRole('button', { name: 'Next swipe for floor #2' }));
    await waitFor(() => {
        expect(screen.getByLabelText('Swipe 2 of 3').textContent).toBe('2/3');
        expect(screen.getByRole('complementary', { name: 'Contextual inspector' }).textContent).toContain('齿轮室线');
    });

    // Sending a message streams a reply and appends floors.
    const composer = screen.getByRole('textbox', { name: 'Chat message composer' });
    fireEvent.change(composer, { target: { value: '我们立即前往地下钟摆室。' } });
    fireEvent.click(screen.getByRole('button', { name: 'Send' }));
    await waitFor(() => {
        expect(screen.getByRole('status').textContent).toContain('5 floors');
    });

    // Forking from floor #1 creates a real persisted separate branched chat (original chat remains 5 floors!).
    const floor1 = document.querySelector('[data-tt-floor-index="1"]');
    expect(floor1).toBeTruthy();
    fireEvent.click(within(floor1 as HTMLElement).getByRole('button', { name: 'Fork Branch' }));
    await waitFor(() => {
        expect(screen.getByRole('status').textContent).toContain('2 floors');
        expect(screen.getByRole('complementary', { name: 'Character and Chat Library' }).textContent).toContain('Chats (3)');
        expect(screen.getByRole('complementary', { name: 'Character and Chat Library' }).textContent).toContain('5 msgs');
    });
});

test('ScriptActionBar SHA-256 approval, 7-scope Inspector isolation, and Assistant Tool Host lifecycle work end-to-end', async () => {
    const client = createPreviewShellClient();
    const registeredTools: string[] = [];
    const disabledTools: string[] = [];
    const toolsApi = {
        register: (def: { extensionId: string; name: string }) => {
            registeredTools.push(`${def.extensionId}:${def.name}`);
            return Promise.resolve();
        },
        setEnabled: (id: string, enabled: boolean) => {
            if (!enabled) disabledTools.push(id);
            return Promise.resolve();
        },
        list: () => Promise.resolve({ tools: [], diagnostics: [] }),
    };

    const { unmount } = render(<NativeShellApp client={client} toolsApi={toolsApi} />);

    await waitFor(() => {
        expect(screen.getByRole('region', { name: 'Pending script approvals' })).toBeTruthy();
        expect(registeredTools.length).toBeGreaterThanOrEqual(10);
    });
    expect(registeredTools).not.toContain('native-shell:script.approve');

    // Approve pending preset script (SHA-256 verified) and execute its declarative button.
    const pendingRegion = screen.getByRole('region', { name: 'Pending script approvals' });
    fireEvent.click(within(pendingRegion).getByRole('button', { name: 'Approve & Run' }));
    const rollBtn = await screen.findByRole('button', { name: '检定 1d100' });
    fireEvent.click(rollBtn);

    await waitFor(() => {
        const inspector = screen.getByRole('complementary', { name: 'Contextual inspector' });
        expect(inspector.textContent).toContain('lastRoll');
        expect(inspector.textContent).toContain('28');
    });

    // Switching to extension scope requires explicit extensionId and never leaks chat variables.
    const inspector = screen.getByRole('complementary', { name: 'Contextual inspector' });
    fireEvent.click(within(inspector).getByRole('button', { name: 'extension' }));
    await waitFor(() => {
        expect(inspector.textContent).toContain('Enter an extension ID');
        expect(inspector.textContent).not.toContain('lastRoll');
    });

    unmount();
    await waitFor(() => {
        expect(disabledTools.length).toBe(registeredTools.length);
    });
});

test('All 6 Native Shell workspaces, Agent Sessions, auto perf profile, theme toggle, and Direct Typed Command Bus operate cleanly', async () => {
    const client = createPreviewShellClient();
    render(<NativeShellApp client={client} />);

    await waitFor(() => {
        expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy();
    });

    // 1. WorldInfo Studio: hybrid 4-path search.
    fireEvent.click(screen.getByRole('button', { name: 'WorldInfo Studio' }));
    const queryInput = await screen.findByRole('textbox', { name: 'Retrieval Query' });
    fireEvent.change(queryInput, { target: { value: '银匙' } });
    fireEvent.click(screen.getByRole('button', { name: 'Search' }));
    await waitFor(() => {
        expect(screen.getByRole('region', { name: 'WorldInfo Editor and Hybrid Search' }).textContent).toContain('worldinfo:星渊钟楼设定集#102');
    });

    // 2. Presets & EJS Workbench: preview EJS & compile 3-segment context.
    fireEvent.click(screen.getByRole('button', { name: 'Presets & EJS Workbench' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Preview EJS' }));
    await waitFor(() => {
        expect(screen.getByRole('region', { name: 'Preset Editor and Live EJS Workbench' }).textContent).toContain('林清禾');
        expect(screen.getByRole('button', { name: 'Compile 3-Segment Context' }).hasAttribute('disabled')).toBe(false);
    });
    fireEvent.click(screen.getByRole('button', { name: 'Compile 3-Segment Context' }));
    await waitFor(() => {
        expect(screen.getByRole('region', { name: 'Preset Editor and Live EJS Workbench' }).textContent).toContain('Compiled 3-Segment Context Provenance');
    });

    // 3. TavernHelper Scripts workspace.
    fireEvent.click(screen.getByRole('button', { name: 'TavernHelper Scripts' }));
    expect(await screen.findByRole('heading', { level: 2, name: 'Scoped Scripts' })).toBeTruthy();

    // 4. Agent & MCP Studio: create Agent Session + toggle MCP server.
    fireEvent.click(screen.getByRole('button', { name: 'Agent & MCP Studio' }));
    fireEvent.click(await screen.findByRole('button', { name: '+ New Session' }));
    fireEvent.click(await screen.findByRole('button', { name: 'Enable' }));
    await waitFor(() => {
        const text = screen.getByRole('region', { name: 'Agent, MCP, and LLM Connections Studio' }).textContent;
        expect(text).toContain('2/2 MCP Active');
    });

    // 5. Settings & Sync: verify 'auto' perf profile option & switch to Warm Paper Light.
    fireEvent.click(screen.getByRole('button', { name: 'Settings & Sync' }));
    const perfSelect = await screen.findByLabelText('Performance Profile');
    expect((perfSelect as HTMLSelectElement).value).toBe('auto');
    fireEvent.click(screen.getByRole('button', { name: 'Warm Paper Light' }));
    await waitFor(() => {
        expect(document.documentElement.dataset.ttTheme).toBe('light');
    });

    // 6. Right Inspector Assistant tab: execute direct typed command & verify invalid JSON guard.
    fireEvent.click(screen.getByRole('tab', { name: 'Assistant' }));
    const cmdSelect = await screen.findByLabelText('Command');
    fireEvent.change(cmdSelect, { target: { value: 'shell.navigate' } });
    const argsBox = screen.getByLabelText('Arguments (JSON)');
    fireEvent.change(argsBox, { target: { value: '{not-valid-json' } });
    fireEvent.click(screen.getByRole('button', { name: 'Run Command' }));
    await waitFor(() => {
        expect(screen.getByRole('complementary', { name: 'Contextual inspector' }).textContent).toContain('Invalid JSON arguments');
    });

    fireEvent.change(argsBox, { target: { value: '{"view":"chat"}' } });
    fireEvent.click(screen.getByRole('button', { name: 'Run Command' }));
    await waitFor(() => {
        expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy();
        expect(screen.getByRole('complementary', { name: 'Contextual inspector' }).textContent).toContain('Navigated to view "chat"');
    });
});

test('Opaque floor sandbox reads canonical initial mirror synchronously, Assistant shows Runtime Host status, and Model ID input updates cleanly', async () => {
    const baseClient = createPreviewShellClient();
    const sandboxProbeHtml = [
        '<div id="hud">canonical mirror probe</div>',
        '<script>',
        'const vars = TavernHelper.getVariables();',
        'if (vars && typeof vars.then !== "function" && typeof vars.affection === "number" && vars.sandboxReadAffection === undefined) {',
        '  TavernHelper.insertOrAssignVariables({ sandboxReadAffection: vars.affection });',
        '}',
        '</script>',
    ].join('');
    const client: NativeShellClient = {
        ...baseClient,
        loadChatMessages: async (avatar, fileName, maxLines) => {
            const payload = await baseClient.loadChatMessages(avatar, fileName, maxLines);
            const lastIdx = payload.messages.length - 1;
            if (lastIdx < 0) return payload;
            return {
                ...payload,
                messages: payload.messages.map((msg, idx) =>
                    idx === lastIdx
                        ? { ...msg, content: `HUD sync probe\n\n${sandboxProbeHtml}`, hasSandboxHtml: true }
                        : msg,
                ),
            };
        },
    };

    render(<NativeShellApp client={client} />);

    await waitFor(() => {
        expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy();
    });

    // R2-P1-08: real opaque-origin sandbox synchronously reads affection=74 from initialMirror
    // and writes sandboxReadAffection=74 back through the MessageChannel bridge into the Inspector.
    await waitFor(
        () => {
            const inspectorText = screen.getByRole('complementary', { name: 'Contextual inspector' }).textContent;
            expect(inspectorText).toContain('sandboxReadAffection');
            expect(inspectorText).toContain('74');
        },
        { timeout: 5000 },
    );

    // R2-P1-01: default LLM route is empty (null) and selecting a connection reveals Active model ID input.
    const connectionSelect = screen.getByRole<HTMLSelectElement>('combobox', { name: 'Active LLM connection' });
    expect(connectionSelect.value).toBe('');
    fireEvent.change(connectionSelect, { target: { value: 'conn-claude' } });
    const modelInput = await screen.findByLabelText<HTMLInputElement>('Active model ID');
    fireEvent.change(modelInput, { target: { value: 'claude-sonnet-4-5' } });
    await waitFor(() => {
        expect(modelInput.value).toBe('claude-sonnet-4-5');
    });

    // R2-P1-07: Assistant tab surfaces explicit Runtime Host status badge (Preview mode or registered).
    fireEvent.click(screen.getByRole('tab', { name: 'Assistant' }));
    await waitFor(() => {
        const inspectorText = screen.getByRole('complementary', { name: 'Contextual inspector' }).textContent;
        expect(inspectorText).toMatch(/preview mode|registered/i);
    });
});

test('R3-P1-04: existing mounted floor sandbox iframe keeps exact DOM identity across 60 streaming tokens', async () => {
    const baseClient = createPreviewShellClient();
    let emittedChunks = 0;
    const wrappedClient: NativeShellClient = {
        ...baseClient,
        streamChatCompletion: async (_input, handlers) => {
            const generationId = 'gen_r3_p1_04_stream';
            handlers.onStart?.(generationId);
            let fullText = '';
            for (let i = 1; i <= 60; i += 1) {
                await new Promise<void>((resolve) => {
                    setTimeout(resolve, 1);
                });
                const chunk = `tok${i} `;
                fullText += chunk;
                emittedChunks += 1;
                handlers.onToken(chunk, fullText);
            }
            return {
                status: 'completed',
                generationId,
                text: fullText,
                stateId: 'st_clocktower_03',
            };
        },
    };

    render(<NativeShellApp client={wrappedClient} />);

    await waitFor(() => {
        expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy();
        expect(
            document.querySelectorAll<HTMLIFrameElement>('iframe[title="TavernHelper sandboxed card"]').length,
        ).toBeGreaterThanOrEqual(1);
    });

    const initialFrame0 = document.querySelectorAll<HTMLIFrameElement>('iframe[title="TavernHelper sandboxed card"]')[0];
    if (!initialFrame0) throw new Error('Expected floor #0 sandbox iframe to be mounted');
    expect(initialFrame0.closest('[data-tt-floor-index="0"]')).toBeTruthy();
    initialFrame0.dataset.ttR3Sentinel = 'floor0-alive';

    const composer = screen.getByRole('textbox', { name: 'Chat message composer' });
    fireEvent.change(composer, { target: { value: '流式输出 60 个分片验证楼层沙箱不重建。' } });
    fireEvent.click(screen.getByRole('button', { name: 'Send' }));

    await waitFor(
        () => {
            expect(screen.getByRole('status').textContent).toContain('5 floors');
        },
        { timeout: 5000 },
    );

    expect(emittedChunks).toBe(60);
    const afterFrame0 = document.querySelectorAll<HTMLIFrameElement>('iframe[title="TavernHelper sandboxed card"]')[0];
    expect(afterFrame0).toBe(initialFrame0);
    expect(afterFrame0?.dataset.ttR3Sentinel).toBe('floor0-alive');
});

const isUnknownArray = (v: unknown): v is readonly unknown[] => Array.isArray(v);
const readMirrorChat = (m: Record<string, unknown>): readonly unknown[] => { const c = m['chat']; if (!isUnknownArray(c)) throw new Error('Expected mirror.chat array'); return c; };

test('R5-P2-01: createFloorMirrorMemo preserves committed snapshots across continue/chat streams and Continue keeps floor #0 iframe identity', async () => {
    const unitStore = createNativeShellStore(createPreviewShellClient());
    await unitStore.bootstrap();
    const base = unitStore.getSnapshot();
    const floor2 = base.messages[2];
    if (!base.stableChatId || !floor2) throw new Error('Expected bootstrapped 3-floor preview chat');

    const keyF2 = `message:${base.stableChatId}:2:${floor2.swipeId}`;
    const committed: NativeShellState = { ...base, scopedVariables: { ...base.scopedVariables, [keyF2]: { scope: 'message', scopeKey: keyF2, revision: 1, variables: { tag: 'f2-committed' }, stateId: null, error: null, loaded: true } } };
    const ctxSig = `${base.stableChatId}|${base.selectedCharacterAvatar ?? ''}|${base.selectedChatFile ?? ''}|${base.selectedPresetName ?? ''}`;
    const floor0Key = `${base.stableChatId}:${base.messages[0]?.id ?? 'msg-0'}`;
    const memo = createFloorMirrorMemo();
    memo.prepare(committed, ctxSig);
    const mirrorBefore = memo.getForFloor(floor0Key, 0, 0, committed);

    const streamFloor2 = (content: string): NativeShellState => ({ ...committed, isGenerating: true, streamingMessageId: floor2.id, messages: committed.messages.map((m) => (m.id === floor2.id ? { ...m, content } : m)) });
    const chunk1 = streamFloor2('mutated streaming chunk 1');
    memo.prepare(chunk1, ctxSig);
    const mirrorChunk1 = memo.getForFloor(floor0Key, 0, 0, chunk1);
    expect(mirrorChunk1).toBe(mirrorBefore);
    expect(mirrorChunk1['lastMessageId']).toBe(2);
    expect(mirrorChunk1['variables']).toMatchObject({ latestMessage: { tag: 'f2-committed' } });
    const chat1 = readMirrorChat(mirrorChunk1);
    expect(chat1).toHaveLength(3);
    expect(chat1[2]).toMatchObject({ message_id: 2, mes: floor2.content });

    const chunk2 = streamFloor2('mutated streaming chunk 2');
    memo.prepare(chunk2, ctxSig);
    expect(memo.getForFloor(floor0Key, 0, 0, chunk2)).toBe(mirrorChunk1);

    const placeholderState: NativeShellState = { ...committed, isGenerating: true, streamingMessageId: 'ast-stream-99', messages: [...committed.messages, { ...floor2, id: 'ast-stream-99', messageId: 3, content: 'draft', swipes: ['draft'], swipeId: 0, hasSandboxHtml: false }] };
    memo.prepare(placeholderState, ctxSig);
    const mirrorPlaceholder = memo.getForFloor(floor0Key, 0, 0, placeholderState);
    expect(mirrorPlaceholder).toBe(mirrorBefore);
    expect(mirrorPlaceholder['lastMessageId']).toBe(2);
    expect(readMirrorChat(mirrorPlaceholder)).toHaveLength(3);

    const baseClient = createPreviewShellClient();
    await baseClient.saveChatMessage({ stableChatId: base.stableChatId }, 2, 'Floor #2 base text.');
    let emittedChunks = 0; let seenMode: string | undefined;
    const wrappedClient: NativeShellClient = {
        ...baseClient,
        streamChatCompletion: async (input, handlers) => {
            seenMode = input.mode; const generationId = 'gen_r5_p2_01_continue'; handlers.onStart?.(generationId);
            let fullText = '';
            for (let i = 1; i <= 15; i += 1) {
                await new Promise<void>((resolve) => { setTimeout(resolve, 1); });
                const chunk = ` cont${i}`; fullText += chunk; emittedChunks += 1; handlers.onToken(chunk, fullText);
            }
            return { status: 'completed', generationId, text: fullText, stateId: 'st_clocktower_03' };
        },
    };
    render(<NativeShellApp client={wrappedClient} />);
    await waitFor(() => {
        expect(screen.getByRole('heading', { level: 1, name: '林清禾' })).toBeTruthy();
        expect(document.querySelectorAll<HTMLIFrameElement>('iframe[title="TavernHelper sandboxed card"]').length).toBeGreaterThanOrEqual(1);
    });
    const initialFrame0 = document.querySelectorAll<HTMLIFrameElement>('iframe[title="TavernHelper sandboxed card"]')[0];
    if (!initialFrame0) throw new Error('Expected floor #0 sandbox iframe to be mounted');
    expect(initialFrame0.closest('[data-tt-floor-index="0"]')).toBeTruthy();
    initialFrame0.dataset.ttR5Sentinel = 'floor0-alive';

    fireEvent.click(screen.getByRole('button', { name: 'Continue' }));
    await waitFor(() => {
        expect(screen.getByRole('status').textContent).toContain('3 floors');
        expect(document.querySelector('[data-tt-floor-index="2"]')?.textContent).toContain('cont15');
    }, { timeout: 5000 });
    expect(seenMode).toBe('continue');
    expect(emittedChunks).toBe(15);
    expect(document.querySelector('[data-tt-floor-index="2"]')?.textContent).toContain('Floor #2 base text.');
    const afterFrame0 = document.querySelectorAll<HTMLIFrameElement>('iframe[title="TavernHelper sandboxed card"]')[0];
    expect(afterFrame0).toBe(initialFrame0);
    expect(afterFrame0?.dataset.ttR5Sentinel).toBe('floor0-alive');
});
