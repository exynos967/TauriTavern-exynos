import assert from 'node:assert/strict';
import test from 'node:test';

import {
    CAPTION_UNAVAILABLE_MESSAGE,
    CaptionRequestError,
    createCaptionIpc,
} from '../src/scripts/tauri/ipc/caption-ipc.js';

const IMAGE = 'data:image/png;base64,AAAA';

function createCaptionClient(invokeChatCompletion, listModels = async () => ({ data: [] })) {
    return createCaptionIpc({ invokeChatCompletion, listModels });
}

test('caption IPC delegates supported providers to quiet multimodal chat completion', async () => {
    const calls = [];
    const client = createCaptionClient(async (dto, signal) => {
        calls.push({ dto, signal });
        return {
            choices: [{ message: { content: `  ${dto.chat_completion_source} caption  ` } }],
        };
    });
    const signal = {};
    const cases = [
        ['openai', 'openai', 'openai'],
        ['openrouter', 'openai', 'openrouter'],
        ['custom', 'openai', 'custom'],
        ['anthropic', 'anthropic', 'claude'],
        ['google', 'google', 'makersuite'],
        ['vertexai', 'google', 'vertexai'],
        ['cohere', 'openai', 'cohere'],
        ['groq', 'openai', 'groq'],
        ['mistral', 'openai', 'mistralai'],
        ['xai', 'openai', 'xai'],
        ['moonshot', 'openai', 'moonshot'],
        ['nanogpt', 'openai', 'nanogpt'],
        ['chutes', 'openai', 'chutes'],
        ['electronhub', 'openai', 'electronhub'],
        ['pollinations', 'openai', 'pollinations'],
        ['workers_ai', 'openai', 'workers_ai'],
        ['zai', 'openai', 'zai'],
    ];

    for (const [api, group, source] of cases) {
        const result = await client.captionImage(
            group,
            {
                api,
                image: IMAGE,
                prompt: 'Describe this image.',
                model: `${api}-model`,
                reverse_proxy: 'https://proxy.example/v1',
                proxy_password: 'proxy-secret',
                server_url: 'https://custom.example/v1',
                custom_include_headers: { 'X-Test': 'yes' },
                custom_include_body: { temperature: 0.2 },
                custom_exclude_body: ['seed'],
                vertexai_auth_mode: 'full',
                vertexai_region: 'us-central1',
                vertexai_express_project_id: 'project-id',
                zai_endpoint: 'coding',
                workers_ai_account_id: 'account-id',
                moonshot_endpoint: 'cn',
                pollinations_endpoint: 'anonymous',
            },
            { signal },
        );

        assert.deepEqual(result, { caption: `${source} caption` }, api);
        const call = calls.at(-1);
        assert.equal(call.signal, signal, api);
        assert.equal(call.dto.chat_completion_source, source, api);
        assert.equal(call.dto.model, `${api}-model`, api);
        assert.equal(call.dto.type, 'quiet', api);
        assert.equal(call.dto.stream, false, api);
        assert.equal(call.dto.messages[0].role, 'user', api);
        assert.equal(call.dto.messages[0].content.length, 2, api);
    }

    const bySource = Object.fromEntries(calls.map(({ dto }) => [dto.chat_completion_source, dto]));
    assert.equal(bySource.claude.messages[0].content[0].type, 'image_url');
    assert.equal(bySource.claude.max_tokens, 4096);
    assert.equal(bySource.custom.custom_url, 'https://custom.example/v1');
    assert.equal(bySource.custom.custom_api_format, 'openai_compat');
    assert.deepEqual(bySource.custom.custom_include_headers, { 'X-Test': 'yes' });
    assert.equal(bySource.vertexai.vertexai_auth_mode, 'full');
    assert.equal(bySource.vertexai.vertexai_region, 'us-central1');
    assert.equal(bySource.workers_ai.workers_ai_account_id, 'account-id');
    assert.equal(bySource.moonshot.moonshot_endpoint, 'cn');
    assert.equal(bySource.pollinations.pollinations_endpoint, 'anonymous');
    assert.equal(bySource.zai.zai_endpoint, 'coding');
    assert.equal(bySource.zai.max_tokens, 4096);
});

test('caption IPC accepts direct provider names as the first argument', async () => {
    const calls = [];
    const client = createCaptionClient(async (dto) => {
        calls.push(dto);
        return { choices: [{ message: { content: 'direct provider caption' } }] };
    });

    const result = await client.captionImage('zai', {
        image: IMAGE,
        prompt: 'Describe.',
        model: 'glm-4v',
        zai_endpoint: 'coding',
    });

    assert.deepEqual(result, { caption: 'direct provider caption' });
    assert.equal(calls[0].chat_completion_source, 'zai');
    assert.equal(calls[0].zai_endpoint, 'coding');
    assert.equal(calls[0].max_tokens, 4096);
});

test('caption IPC rejects unsupported sources and invalid media before invoking Rust', async () => {
    let invokeCount = 0;
    const client = createCaptionClient(async () => {
        invokeCount += 1;
        return { choices: [{ message: { content: 'caption' } }] };
    });

    for (const provider of ['extra', 'horde', 'ollama']) {
        await assert.rejects(
            client.captionImage(provider, {}),
            (error) => error instanceof CaptionRequestError
                && error.status === 501
                && error.message === CAPTION_UNAVAILABLE_MESSAGE,
            provider,
        );
    }

    await assert.rejects(
        client.captionImage('openai', { api: 'aimlapi', image: IMAGE, prompt: 'Describe.', model: 'gpt-4o' }),
        (error) => error instanceof CaptionRequestError
            && error.status === 501
            && /aimlapi/.test(error.message),
    );

    await assert.rejects(
        client.captionImage('openai', { api: 'openai', image: 'AAAA', prompt: 'Describe.', model: 'gpt-4o' }),
        (error) => error instanceof CaptionRequestError && error.status === 400,
    );

    await assert.rejects(
        client.captionImage('openai', { api: 'openai', image: 'data:video/mp4;base64,AAAA', prompt: 'Describe.', model: 'gpt-4o' }),
        (error) => error instanceof CaptionRequestError && error.status === 400,
    );

    await assert.rejects(
        client.captionImage('openai', { api: 'anthropic', image: IMAGE, prompt: 'Describe.', model: 'claude' }),
        (error) => error instanceof CaptionRequestError && error.status === 400,
    );
    assert.equal(invokeCount, 0);
});

test('caption IPC preserves video parts, aborts on cancellation, and fails with 502 on missing or failed model output', async () => {
    let nextResult = {
        choices: [{ message: { content: 'video caption' } }],
    };
    const calls = [];
    const client = createCaptionClient(async (dto) => {
        calls.push(dto);
        if (nextResult instanceof Error || (nextResult && typeof nextResult === 'object' && 'Cancelled' in nextResult)) {
            throw nextResult;
        }
        return nextResult;
    });
    const body = {
        api: 'zai',
        image: 'data:video/mp4;base64,AAAA',
        prompt: 'Describe this video.',
        model: 'glm-4v',
    };

    const success = await client.captionImage('openai', body);
    assert.deepEqual(success, { caption: 'video caption' });
    assert.equal(calls[0].messages[0].content[1].type, 'video_url');

    const originalConsoleError = console.error;
    console.error = () => {};
    try {
        nextResult = { choices: [{ message: { content: '' } }] };
        await assert.rejects(
            client.captionImage('openai', body),
            (error) => error instanceof CaptionRequestError
                && error.status === 502
                && /missing assistant text/.test(error.message),
        );

        nextResult = new Error('provider unavailable');
        await assert.rejects(
            client.captionImage('openai', body),
            (error) => error instanceof CaptionRequestError
                && error.status === 502
                && error.message === 'provider unavailable'
                && error.payload?.error?.message === 'provider unavailable',
        );
    } finally {
        console.error = originalConsoleError;
    }

    nextResult = { Cancelled: 'User cancelled captioning' };
    await assert.rejects(
        client.captionImage('openai', body),
        { name: 'AbortError' },
    );
});

test('listMultimodalModels lists vision models for supported providers and rejects unsupported ones with 404', async () => {
    const requests = [];
    const client = createCaptionClient(async () => {
        throw new Error('captioning is not expected');
    }, async (dto) => {
        requests.push(dto);
        if (dto.chat_completion_source === 'openrouter') {
            return {
                data: [
                    { id: 'vision', architecture: { input_modalities: ['text', 'image'] } },
                    { id: 'text', architecture: { input_modalities: ['text'] } },
                ],
            };
        }
        if (dto.chat_completion_source === 'mistralai') {
            return {
                data: [
                    { id: 'pixtral', capabilities: { vision: true } },
                    { id: 'mistral-small', capabilities: { vision: false } },
                ],
            };
        }
        return {
            data: [
                { id: 'kimi-vision', supports_image_in: true },
                { id: 'kimi', supports_image_in: false },
            ],
        };
    });

    assert.deepEqual(await client.listMultimodalModels('openrouter', {}), ['vision']);
    assert.deepEqual(await client.listMultimodalModels('mistral', {}), ['pixtral']);
    assert.deepEqual(await client.listMultimodalModels('moonshot', { moonshot_endpoint: 'cn' }), ['kimi-vision']);

    await assert.rejects(
        client.listMultimodalModels('aimlapi', {}),
        (error) => error instanceof CaptionRequestError && error.status === 404,
    );

    assert.deepEqual(requests, [
        { chat_completion_source: 'openrouter' },
        { chat_completion_source: 'mistralai' },
        { moonshot_endpoint: 'cn', chat_completion_source: 'moonshot' },
    ]);
});
