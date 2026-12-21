import { expect, test } from '@rstest/core';
import { createFrontend } from '../helpers/frontend.mjs';

const { window, load, startHost } = await createFrontend();
const invoke = window.__TAURI_INTERNALS__.invoke;
const captured = [];

window.__TAURI_INTERNALS__.invoke = async (command, args, options) => {
    if (command === 'compile_chat_context_preview') {
        captured.push(args.dto);
        return {
            source: 'openai',
            model: 'gpt-4o',
            endpoint: 'https://api.openai.com/v1/chat/completions',
            requestRaw: JSON.stringify({ model: 'gpt-4o', messages: [{ role: 'system', content: 'Narrator' }] }),
            requestReadable: 'SYSTEM: Narrator',
            view: {
                request: {
                    kind: 'chat',
                    system: [],
                    messages: [{ role: 'system', parts: [{ type: 'text', text: 'Narrator', cacheBreakpoint: false }] }],
                    tools: [],
                    parameters: [],
                },
            },
            provenance: {
                staticPrefixEndIndex: 1,
                historyEndIndex: 1,
                totalTokens: 12,
                staticPrefixTokens: 12,
                historyTokens: 0,
                ephemeralTailTokens: 0,
                pieces: [{
                    segment: 'staticPrefix',
                    sourceKind: 'preset',
                    identifier: 'main',
                    label: 'Main Prompt',
                    tokens: 12,
                    cachePinned: true,
                    messageIndex: 0,
                }],
                templateTrace: {
                    durationMs: 2,
                    mutations: [{ scope: 'local', key: 'hp', previousValue: 100, nextValue: 90, source: 'preset:main' }],
                    errors: [],
                },
            },
        };
    }
    return invoke(command, args, options);
};

await startHost();
const script = await load('script.js');

script.characters.push({
    name: 'Keeper',
    avatar: 'Keeper.png',
    chat: 'keeper-chat',
    shallow: false,
    description: '',
    personality: '',
    scenario: '',
    mes_example: '',
    first_mes: '',
    data: { extensions: {} },
});
script.setCharacterId(script.characters.length - 1);
script.setCharacterName('Keeper');

test('requestInspector.preview calls Rust compile_chat_context_preview directly and returns native provenance', async () => {
    captured.length = 0;
    const result = await window.__TAURITAVERN__.api.dev.requestInspector.preview({
        chatRef: { kind: 'character', characterId: 'Keeper', fileName: 'keeper-chat' },
        stableChatId: 'stable-keeper-1',
        presetName: 'Default',
    });

    expect(captured).toHaveLength(1);
    expect(captured[0]).toMatchObject({
        chatRef: { kind: 'character', characterId: 'Keeper', fileName: 'keeper-chat' },
        stableChatId: 'stable-keeper-1',
        presetName: 'Default',
        generationType: 'normal',
        compilationMode: 'standard',
        includeWorldInfo: true,
    });
    expect(result.provenance.pieces[0]).toMatchObject({
        segment: 'staticPrefix',
        sourceKind: 'preset',
        identifier: 'main',
        cachePinned: true,
    });
    expect(result.provenance.templateTrace.mutations).toEqual([
        { scope: 'local', key: 'hp', previousValue: 100, nextValue: 90, source: 'preset:main' },
    ]);
});

test('requestInspector.preview rejects cleanly when no chat is open', async () => {
    const prevCurrent = window.__TAURITAVERN__.api.chat.current;
    window.__TAURITAVERN__.api.chat.current = { ...prevCurrent, ref: () => null };
    try {
        await expect(window.__TAURITAVERN__.api.dev.requestInspector.preview()).rejects.toThrow(
            /request_preview\.chat_required/,
        );
    } finally {
        window.__TAURITAVERN__.api.chat.current = prevCurrent;
    }
});
