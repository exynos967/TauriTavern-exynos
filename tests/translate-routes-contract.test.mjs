import assert from 'node:assert/strict';
import test from 'node:test';

import { getSillyTavernLocale } from '../src/tauri/main/adapters/st/sillytavern-i18n.js';
import { translateText } from '../src/scripts/tauri/ipc/translate-ipc.js';

test('translate IPC forwards single-text provider request to backend', async () => {
    const calls = [];
    const translated = await translateText(
        'google',
        { text: '你好', lang: 'en' },
        async (command, args) => {
            calls.push({ command, args });
            return 'Hello';
        },
    );

    assert.equal(translated, 'Hello');
    assert.deepEqual(calls, [
        {
            command: 'translate_text',
            args: {
                provider: 'google',
                body: { text: '你好', lang: 'en' },
                locale: getSillyTavernLocale(),
            },
        },
    ]);
});

test('translate IPC supports batched chunk payloads and null backend output', async () => {
    const calls = [];
    const translated = await translateText(
        '/yandex/extra',
        { chunks: ['Hello', 'World'], lang: 'zh' },
        async (command, args) => {
            calls.push({ command, args });
            return null;
        },
    );

    assert.equal(translated, '');
    assert.deepEqual(calls, [
        {
            command: 'translate_text',
            args: {
                provider: 'yandex',
                body: { chunks: ['Hello', 'World'], lang: 'zh' },
                locale: getSillyTavernLocale(),
            },
        },
    ]);
});

test('translate IPC rejects missing provider without invoking backend', async () => {
    let called = false;
    await assert.rejects(
        () => translateText('   ', { text: 'Hello', lang: 'en' }, async () => {
            called = true;
            return '';
        }),
        (error) => {
            assert.equal(error.status, 404);
            assert.equal(error.message, 'Not found: Missing translate provider');
            return true;
        },
    );
    assert.equal(called, false);
});

test('translate IPC surfaces command errors with status and message', async () => {
    await assert.rejects(
        () => translateText(
            'deepl',
            { text: 'Hello', lang: 'ZH', endpoint: 'free' },
            async () => {
                throw new Error('Bad request: No DeepL API key');
            },
        ),
        (error) => {
            assert.equal(error.status, 400);
            assert.equal(error.message, 'Bad request: No DeepL API key');
            return true;
        },
    );
});
