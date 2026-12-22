import assert from 'node:assert/strict';
import test from 'node:test';

import { buildCompilePreviewDto } from '../src/tauri/main/services/dev-logging/compile-preview-context.js';

function withWindow(mockWindow, fn) {
    const prevWindow = globalThis.window;
    globalThis.window = mockWindow;
    return Promise.resolve()
        .then(fn)
        .finally(() => {
            if (prevWindow === undefined) {
                delete globalThis.window;
            } else {
                globalThis.window = prevWindow;
            }
        });
}

test('buildCompilePreviewDto fails fast when active chatRef is missing', async () => {
    await withWindow({ __TAURITAVERN__: { api: { chat: { current: { ref: () => null } } } } }, async () => {
        await assert.rejects(
            () => buildCompilePreviewDto(),
            /request_preview\.chat_required/,
        );
    });
});

test('buildCompilePreviewDto fails fast when stableId cannot be resolved instead of fabricating pseudo id', async () => {
    const chatRef = { kind: 'character', characterId: 'Alice', fileName: 'chat.jsonl' };
    await withWindow({
        __TAURITAVERN__: {
            api: {
                chat: {
                    current: { ref: () => chatRef },
                    open: () => ({
                        stableId: async () => {
                            throw new Error('chat_metadata.integrity missing');
                        },
                    }),
                },
            },
        },
    }, async () => {
        await assert.rejects(
            () => buildCompilePreviewDto(),
            /chat_metadata\.integrity missing/,
        );
    });
});

test('buildCompilePreviewDto resolves canonical stableChatId and defaults evaluateEjs to true', async () => {
    const chatRef = { kind: 'character', characterId: 'Alice', fileName: 'chat.jsonl' };
    await withWindow({
        __TAURITAVERN__: {
            api: {
                chat: {
                    current: { ref: () => chatRef },
                    open: () => ({ stableId: async () => 'canonical-integrity-id' }),
                },
            },
        },
    }, async () => {
        const dto = await buildCompilePreviewDto({ userName: 'Traveler' });
        assert.deepEqual(dto.chatRef, chatRef);
        assert.equal(dto.stableChatId, 'canonical-integrity-id');
        assert.equal(dto.userName, 'Traveler');
        assert.equal(dto.evaluateEjs, true);

        const explicitOff = await buildCompilePreviewDto({ userName: 'Traveler', evaluateEjs: false });
        assert.equal(explicitOff.evaluateEjs, false);

        window.SillyTavern = { getContext: () => ({ isPromptTemplateDelegatedToThirdParty: () => true }) };
        const delegated = await buildCompilePreviewDto({ userName: 'Traveler' });
        assert.equal(delegated.evaluateEjs, false);
    });
});
