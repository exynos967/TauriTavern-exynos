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

test('pre-stream cancellation and start failures are handled before returning SSE 200', async () => {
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

    const failingClient = await createAiClient(async (command) => {
        if (command === 'start_chat_completion_stream') {
            throw { Forbidden: 'iOS policy disabled capability: llm.chat_completion_sources' };
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    const failure = await withoutConsoleErrors(() => failingClient.generateChatCompletion({
        stream: true,
    }));

    assert.equal(failure.status, 403);
    assert.deepEqual(await failure.json(), {
        error: { message: 'iOS policy disabled capability: llm.chat_completion_sources' },
    });
});

test('chat completion returns structured error responses instead of fake HTTP 200 replies', async () => {
    const unauthorizedClient = await createAiClient(async (command) => {
        if (command === 'get_generation_notification_state') {
            return { enabled: false, backgroundShowsProgressUi: false };
        }
        if (command === 'start_chat_completion_stream' || command === 'generate_chat_completion') {
            throw { Unauthorized: 'Invalid API key' };
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    for (const payload of [
        { chat_completion_source: 'claude', model: 'claude-3-7-sonnet', stream: true },
        { chat_completion_source: 'makersuite', google_model: 'gemini-2.5-pro', stream: true },
        { chat_completion_source: 'openai', openai_model: 'gpt-4o', stream: true },
        { chat_completion_source: 'openai', openai_model: 'gpt-4o', stream: false },
    ]) {
        const res = await withoutConsoleErrors(() => unauthorizedClient.generateChatCompletion(payload));
        assert.equal(res.status, 401);
        assert.deepEqual(await res.json(), {
            error: { message: 'Invalid API key' },
        });
    }

    const networkErrorClient = await createAiClient(async (command) => {
        if (command === 'get_generation_notification_state') {
            return { enabled: false, backgroundShowsProgressUi: false };
        }
        if (command === 'generate_chat_completion') {
            throw {
                UpstreamFailure: {
                    code: 'network.timeout',
                    category: 'network',
                    message_key: 'tauritavern.error.network.timeout',
                    endpoint: 'https://api.example.test/v1/chat/completions',
                },
            };
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    const networkRes = await withoutConsoleErrors(() => networkErrorClient.generateChatCompletion({
        chat_completion_source: 'openai',
        stream: false,
    }));
    assert.equal(networkRes.status, 500);
    const networkBody = await networkRes.json();
    assert.equal(networkBody.error.code, 'network.timeout');
    assert.equal(networkBody.error.category, 'network');
    assert.equal(networkBody.error.message_key, 'tauritavern.error.network.timeout');
    assert.equal(networkBody.error.endpoint, 'https://api.example.test/v1/chat/completions');
    assert.match(networkBody.error.message, /timed out/);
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
