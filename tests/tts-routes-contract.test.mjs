import assert from 'node:assert/strict';
import test from 'node:test';

import { getSillyTavernLocale } from '../src/tauri/main/adapters/st/sillytavern-i18n.js';
import {
    TTS_ACTIONS,
    fetchElectronHubModelsResponse,
    invokeTtsAction,
} from '../src/scripts/tauri/ipc/tts-ipc.js';

function encodeBytes(bytes) {
    return Buffer.from(Uint8Array.from(bytes)).toString('base64');
}

function encodeText(text) {
    return Buffer.from(String(text), 'utf8').toString('base64');
}

const EXPECTED_TTS_ACTIONS = [
    'azure/list',
    'azure/generate',
    'google/list-voices',
    'google/generate-voice',
    'google/list-native-voices',
    'google/generate-native-tts',
    'novelai/generate-voice',
    'openai/generate-voice',
    'openai/custom/generate-voice',
    'openai/electronhub/models',
    'openai/electronhub/generate-voice',
    'openai/chutes/generate-voice',
    'speech/elevenlabs/voices',
    'speech/elevenlabs/voice-settings',
    'speech/elevenlabs/synthesize',
    'speech/elevenlabs/history',
    'speech/elevenlabs/history-audio',
    'speech/elevenlabs/voices/add',
    'speech/pollinations/voices',
    'speech/pollinations/generate',
    'volcengine/generate-voice',
    'grok/voices',
    'grok/generate',
    'mimo/generate',
    'minimax/generate-voice',
];

test('tts IPC maps all 25 supported TTS actions to tts_handle', async () => {
    assert.equal(TTS_ACTIONS.length, 25);
    assert.deepEqual([...TTS_ACTIONS], EXPECTED_TTS_ACTIONS);

    const calls = [];
    const invokeFn = async (command, args) => {
        calls.push({ command, args });
        return {
            status: 200,
            contentType: 'application/json; charset=utf-8',
            bodyBase64: encodeText(JSON.stringify({ ok: true, action: args.path })),
        };
    };

    for (const action of EXPECTED_TTS_ACTIONS) {
        const body = { probe: action };
        const response = await invokeTtsAction(action, body, invokeFn);
        assert.equal(response.status, 200);
        assert.equal(response.headers.get('content-type'), 'application/json; charset=utf-8');
        assert.deepEqual(await response.json(), { ok: true, action });
    }

    assert.equal(calls.length, 25);
    for (let i = 0; i < EXPECTED_TTS_ACTIONS.length; i += 1) {
        assert.deepEqual(calls[i], {
            command: 'tts_handle',
            args: {
                path: EXPECTED_TTS_ACTIONS[i],
                body: { probe: EXPECTED_TTS_ACTIONS[i] },
                locale: getSillyTavernLocale(),
            },
        });
    }
});

test('grok tts IPC delegates binary audio generation to backend command', async () => {
    const invokeCalls = [];
    const body = {
        text: 'Hello world',
        voiceId: 'EVE',
        language: 'en',
        outputFormat: {
            codec: 'mp3',
            sampleRate: 44100,
            bitRate: 192000,
        },
    };

    const response = await invokeTtsAction('grok/generate', body, async (command, args) => {
        invokeCalls.push({ command, args });
        return {
            status: 200,
            contentType: 'audio/mpeg',
            bodyBase64: encodeBytes([1, 2, 3]),
        };
    });

    assert.ok(response);
    assert.equal(response.status, 200);
    assert.equal(response.headers.get('content-type'), 'audio/mpeg');
    assert.deepEqual(Array.from(new Uint8Array(await response.arrayBuffer())), [1, 2, 3]);
    assert.deepEqual(invokeCalls, [
        {
            command: 'tts_handle',
            args: {
                path: 'grok/generate',
                body,
                locale: getSillyTavernLocale(),
            },
        },
    ]);
});

test('tts IPC preserves backend validation response bodies', async () => {
    const message = 'No text provided';
    const response = await invokeTtsAction('azure/generate', {}, async () => ({
        status: 400,
        contentType: 'text/plain; charset=utf-8',
        bodyBase64: encodeText(message),
        statusText: message,
    }));

    assert.ok(response);
    assert.equal(response.status, 400);
    assert.equal(response.statusText, message);
    assert.equal(await response.text(), message);
});

test('minimax tts IPC exposes backend errors as json without invalid statusText', async () => {
    const message = 'API Error: 音色不存在';
    const response = await invokeTtsAction(
        'minimax/generate-voice',
        {
            text: 'hello',
            voiceId: 'Chinese (Mandarin)_Unrestrained_Young_Man',
        },
        async () => ({
            status: 502,
            contentType: 'application/json; charset=utf-8',
            bodyBase64: encodeText(JSON.stringify({ error: message })),
            statusText: message,
        }),
    );

    assert.ok(response);
    assert.equal(response.status, 502);
    assert.equal(response.statusText, '');
    assert.deepEqual(await response.json(), { error: message });
});

test('tts IPC maps command errors, invalid payloads, unknown actions, and ElectronHub models helper', async () => {
    const errorResponse = await invokeTtsAction('openai/generate-voice', { text: 'hi' }, async () => {
        throw new Error('Bad request: OpenAI API key is required');
    });
    assert.equal(errorResponse.status, 400);
    assert.equal(errorResponse.statusText, 'Bad request: OpenAI API key is required');
    assert.equal(await errorResponse.text(), 'Bad request: OpenAI API key is required');

    const invalidPayloadResponse = await invokeTtsAction('mimo/generate', {}, async () => null);
    assert.equal(invalidPayloadResponse.status, 500);
    assert.equal(invalidPayloadResponse.statusText, 'Invalid response');

    let invokedUnknown = false;
    const unknownResponse = await invokeTtsAction('speech/synthesize', { text: 'hi' }, async () => {
        invokedUnknown = true;
        return null;
    });
    assert.equal(invokedUnknown, false);
    assert.equal(unknownResponse.status, 404);
    assert.match(await unknownResponse.text(), /Unsupported TTS route: speech\/synthesize/);

    const electronHubCalls = [];
    const modelsResponse = await fetchElectronHubModelsResponse({}, async (command, args) => {
        electronHubCalls.push({ command, args });
        return {
            status: 200,
            content_type: 'application/json',
            body_base64: encodeText(JSON.stringify([{ id: 'tts-1', endpoints: ['/v1/audio/speech'] }])),
        };
    });
    assert.equal(modelsResponse.status, 200);
    assert.deepEqual(await modelsResponse.json(), [{ id: 'tts-1', endpoints: ['/v1/audio/speech'] }]);
    assert.deepEqual(electronHubCalls, [
        {
            command: 'tts_handle',
            args: {
                path: 'openai/electronhub/models',
                body: {},
                locale: getSillyTavernLocale(),
            },
        },
    ]);
});
