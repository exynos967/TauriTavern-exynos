import assert from 'node:assert/strict';
import test from 'node:test';

function installBrowserShims() {
    globalThis.window ??= {};
    globalThis.document ??= { visibilityState: 'visible' };
    globalThis.localStorage ??= {
        getItem: () => null,
        setItem: () => {},
        removeItem: () => {},
    };
}

async function createAiClient(safeInvoke) {
    installBrowserShims();
    const { createAiGenerationIpc } = await import('../src/scripts/tauri/ipc/ai-generation-ipc.js');
    return createAiGenerationIpc({ safeInvoke });
}

async function withoutConsoleErrors(run) {
    const originalConsoleError = console.error;
    console.error = () => {};
    try {
        return await run();
    } finally {
        console.error = originalConsoleError;
    }
}

test('chat completion status exposes structured network failures and cancellation payloads', async () => {
    const client = await createAiClient(async () => {
        const error = new Error('error sending request for url (https://api.example.test/v1/chat/completions)');
        error.details = {
            code: 'network.proxy_failed',
            category: 'network',
            endpoint: 'https://api.example.test/v1/chat/completions',
            messageKey: 'tauritavern.error.network.proxy_failed',
        };
        throw error;
    });

    const response = await withoutConsoleErrors(() => client.checkChatCompletionStatus({
        chat_completion_source: 'openai',
    }));

    const body = await response.json();
    assert.deepEqual({
        status: response.status,
        error: body.error,
        code: body.code,
        category: body.category,
        messageKey: body.message_key,
        endpoint: body.endpoint,
    }, {
        status: 200,
        error: true,
        code: 'network.proxy_failed',
        category: 'network',
        messageKey: 'tauritavern.error.network.proxy_failed',
        endpoint: 'https://api.example.test/v1/chat/completions',
    });
    assert.match(body.message, /Could not connect through the configured proxy/);

    const cancelledClient = await createAiClient(async () => {
        throw { Cancelled: 'Endpoint authorization cancelled by user' };
    });
    const cancelledResponse = await cancelledClient.checkChatCompletionStatus({
        chat_completion_source: 'openai',
    });
    assert.equal(cancelledResponse.status, 200);
    assert.deepEqual(await cancelledResponse.json(), { cancelled: true, data: [] });

    const abortController = new AbortController();
    abortController.abort();
    await assert.rejects(
        cancelledClient.checkChatCompletionStatus({ chat_completion_source: 'openai' }, { signal: abortController.signal }),
        { name: 'AbortError' },
    );
});

test('chat completion strips spoofed rewrite traces and preserves OpenCode stable chat id', async () => {
    globalThis.__TAURITAVERN__ = {
        api: {
            chat: {
                current: {
                    handle: () => ({ stableId: async () => 'stable-chat' }),
                },
            },
        },
    };
    const calls = [];
    const client = await createAiClient(async (command, args) => {
        calls.push({ command, args });
        return { choices: [{ message: { role: 'assistant', content: 'ok' } }] };
    });
    window.SillyTavern = {
        getContext: () => ({ getCurrentChatId: () => 'current-chat' }),
    };

    const response = await client.generateChatCompletion({
        chat_completion_source: 'opencode',
        type: 'quiet',
        _tauritavern_fetch_rewrite: { spoofed: true },
    });

    assert.equal(response.status, 200);
    const generate = calls.find(call => call.command === 'generate_chat_completion');
    assert.equal(generate.args.dto._tauritavern_stable_chat_id, 'stable-chat');
    assert.equal('_tauritavern_fetch_rewrite' in generate.args.dto, false);
});

test('pre-stream cancellation and quiet start failures are handled before returning SSE 200', async () => {
    const cancelledClient = await createAiClient(async (command) => {
        if (command === 'get_generation_notification_state') {
            return { enabled: false, backgroundShowsProgressUi: false };
        }
        if (command === 'start_chat_completion_stream') {
            throw { Cancelled: 'Endpoint authorization cancelled by user' };
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    await assert.rejects(
        cancelledClient.generateChatCompletion({ stream: true }),
        { name: 'AbortError' },
    );

    const quietErrorClient = await createAiClient(async (command) => {
        if (command === 'start_chat_completion_stream') {
            throw { Forbidden: 'iOS policy disabled capability: llm.chat_completion_sources' };
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    const quietResponse = await withoutConsoleErrors(() => quietErrorClient.generateChatCompletion({
        stream: true,
        type: 'quiet',
    }));

    assert.equal(quietResponse.status, 502);
    assert.deepEqual(await quietResponse.json(), {
        error: { message: 'iOS policy disabled capability: llm.chat_completion_sources' },
    });
});

test('chat completion formats provider-specific error stream chunks and non-stream assistant error replies', async () => {
    const client = await createAiClient(async (command) => {
        if (command === 'get_generation_notification_state') {
            return { enabled: false, backgroundShowsProgressUi: false };
        }
        if (command === 'start_chat_completion_stream' || command === 'generate_chat_completion') {
            throw { Unauthorized: 'Invalid API key' };
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    const cases = [
        {
            name: 'claude',
            payload: { chat_completion_source: 'claude', model: 'claude-3-7-sonnet', stream: true },
            assertChunk: (chunk) => assert.equal(chunk.delta.text, '[API Error]\nInvalid API key'),
        },
        {
            name: 'vertexai-claude',
            payload: { chat_completion_source: 'vertexai', vertexai_model: 'claude-sonnet-4', stream: true },
            assertChunk: (chunk) => assert.equal(chunk.delta.text, '[API Error]\nInvalid API key'),
        },
        {
            name: 'gemini',
            payload: { chat_completion_source: 'makersuite', google_model: 'gemini-2.5-pro', stream: true },
            assertChunk: (chunk) => assert.equal(chunk.candidates[0].content.parts[0].text, '[API Error]\nInvalid API key'),
        },
        {
            name: 'cohere',
            payload: { chat_completion_source: 'cohere', model: 'command-a', stream: true },
            assertChunk: (chunk) => assert.equal(chunk.delta.message.content.text, '[API Error]\nInvalid API key'),
        },
        {
            name: 'openai',
            payload: { chat_completion_source: 'openai', openai_model: 'gpt-4o', stream: true },
            assertChunk: (chunk) => {
                assert.equal(chunk.model, 'gpt-4o');
                assert.equal(chunk.choices[0].delta.content, '[API Error]\nInvalid API key');
            },
        },
    ];

    for (const testCase of cases) {
        const res = await withoutConsoleErrors(() => client.generateChatCompletion(testCase.payload));
        assert.equal(res.status, 200, testCase.name);
        const text = await res.text();
        const frames = text.trim().split('\n\n');
        assert.equal(frames.length, 2, testCase.name);
        assert.equal(frames[1], 'data: [DONE]', testCase.name);
        const parsed = JSON.parse(frames[0].replace(/^data: /, ''));
        testCase.assertChunk(parsed);
    }

    const nonStream = await withoutConsoleErrors(() => client.generateChatCompletion({
        chat_completion_source: 'openai',
        openai_model: 'gpt-4o',
        stream: false,
    }));
    assert.equal(nonStream.status, 200);
    const completion = await nonStream.json();
    assert.equal(completion.model, 'gpt-4o');
    assert.equal(completion.choices[0].message.content, '[API Error]\nInvalid API key');
});

test('non-stream chat completion forwards AbortSignal to cancel_generation', async () => {
    const cancelledRequestIds = [];
    let rejectPending;
    const client = await createAiClient(async (command, args) => {
        if (command === 'get_generation_notification_state') {
            return { enabled: false, backgroundShowsProgressUi: false };
        }
        if (command === 'generate_chat_completion') {
            return new Promise((_resolve, reject) => {
                rejectPending = reject;
            });
        }
        if (command === 'cancel_generation') {
            cancelledRequestIds.push(args.requestId);
            rejectPending?.({ Cancelled: 'aborted' });
            return null;
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    const controller = new AbortController();
    const pending = client.generateChatCompletion(
        { chat_completion_source: 'openai', stream: false },
        { signal: controller.signal },
    );

    await new Promise(resolve => setTimeout(resolve, 10));
    controller.abort();

    await assert.rejects(pending, { name: 'AbortError' });
    assert.equal(cancelledRequestIds.length, 1);
    assert.equal(typeof cancelledRequestIds[0], 'string');
});
