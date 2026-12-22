import assert from 'node:assert/strict';
import test from 'node:test';

async function createTextCompletionClient(safeInvoke) {
    globalThis.window ??= {};
    globalThis.document ??= { visibilityState: 'visible' };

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

test('status projects supports_tokenization into the response header and returns non-JSON on failure', async () => {
    let supportsTokenization = true;
    let shouldFail = false;
    const client = await createTextCompletionClient(async (command) => {
        if (command === 'get_text_completions_status') {
            if (shouldFail) {
                throw { Unauthorized: 'Invalid API key' };
            }
            return {
                result: 'ooba-model',
                data: [{ id: 'ooba-model' }],
                supports_tokenization: supportsTokenization,
            };
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    const withHeader = await client.checkTextCompletionStatus({
        api_type: 'ooba',
        api_server: 'http://127.0.0.1:5000',
    });
    assert.equal(withHeader.status, 200);
    assert.equal(withHeader.headers.get('x-supports-tokenization'), 'true');
    assert.deepEqual(await withHeader.json(), {
        result: 'ooba-model',
        data: [{ id: 'ooba-model' }],
    });

    supportsTokenization = false;
    const withoutHeader = await client.checkTextCompletionStatus({
        api_type: 'llamacpp',
        api_server: 'http://127.0.0.1:8080',
    });
    assert.equal(withoutHeader.status, 200);
    assert.equal(withoutHeader.headers.get('x-supports-tokenization'), null);

    shouldFail = true;
    const failed = await withoutConsoleErrors(() => client.checkTextCompletionStatus({
        api_type: 'llamacpp',
        api_server: 'http://127.0.0.1:8080',
    }));
    assert.equal(failed.ok, false);
    assert.equal(failed.status, 401);
    assert.match(await failed.text(), /Invalid API key/);
});

test('props and ollama/download map invoke results and command errors into standard Responses', async () => {
    const calls = [];
    let failProps = false;
    let failDownload = false;
    const client = await createTextCompletionClient(async (command, args) => {
        calls.push({ command, args });
        if (command === 'get_text_completions_props') {
            if (failProps) {
                throw { NotFound: 'Server does not expose /props' };
            }
            return {
                chat_template: '{{ messages }}',
                chat_template_hash: 'hash-1',
                default_generation_settings: { n_ctx: 8192 },
            };
        }
        if (command === 'download_ollama_model') {
            if (failDownload) {
                throw { BadRequest: 'Invalid model tag' };
            }
            return null;
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    const propsOk = await client.getTextCompletionProps({
        api_type: 'llamacpp',
        api_server: 'http://127.0.0.1:8080',
        model: 'llama3',
    });
    assert.equal(propsOk.status, 200);
    assert.deepEqual(await propsOk.json(), {
        chat_template: '{{ messages }}',
        chat_template_hash: 'hash-1',
        default_generation_settings: { n_ctx: 8192 },
    });

    failProps = true;
    const propsFail = await withoutConsoleErrors(() => client.getTextCompletionProps({
        api_type: 'llamacpp',
        api_server: 'http://127.0.0.1:8080',
    }));
    assert.equal(propsFail.ok, false);
    assert.equal(propsFail.status, 404);

    const downloadOk = await client.downloadOllamaModel({
        name: 'llama3:latest',
        api_server: 'http://127.0.0.1:11434',
    });
    assert.equal(downloadOk.status, 200);
    assert.deepEqual(await downloadOk.json(), { ok: true });

    failDownload = true;
    const downloadFail = await withoutConsoleErrors(() => client.downloadOllamaModel({
        name: '',
        api_server: 'http://127.0.0.1:11434',
    }));
    assert.equal(downloadFail.ok, false);
    assert.equal(downloadFail.status, 400);
    assert.match(downloadFail.statusText, /Invalid model tag/);
});

test('a failed generation is an assistant reply, and a quiet one keeps the upstream error shape', async () => {
    const client = await createTextCompletionClient(async (command) => {
        if (command === 'get_generation_notification_state') {
            return { enabled: false, backgroundShowsProgressUi: false };
        }
        if (command === 'generate_text_completion') {
            throw { Unauthorized: 'KoboldCpp endpoint rejected the API key' };
        }
        if (command === 'start_text_completion_stream') {
            throw { Forbidden: 'iOS policy disabled capability: llm.text_completions.enabled' };
        }
        throw new Error(`Unexpected command: ${command}`);
    });
    const generate = (body) => withoutConsoleErrors(() => client.generateTextCompletion({
        api_type: 'koboldcpp',
        api_server: 'http://127.0.0.1:5001',
        ...body,
    }));

    const reply = await generate({ type: 'normal' });
    assert.equal(reply.status, 200);
    assert.deepEqual(await reply.json(), {
        choices: [{
            index: 0,
            text: '[API Error]\nKoboldCpp endpoint rejected the API key',
            finish_reason: 'stop',
        }],
    });

    const quiet = await generate({ type: 'quiet' });
    assert.equal(quiet.status, 200);
    assert.deepEqual(await quiet.json(), {
        error: true,
        status: 401,
        response: 'KoboldCpp endpoint rejected the API key',
    });

    const quietStream = await generate({ type: 'quiet', stream: true });
    assert.equal(quietStream.status, 502);
    assert.deepEqual(await quietStream.json(), {
        error: { message: 'iOS policy disabled capability: llm.text_completions.enabled' },
    });
});

test('streaming generation forwards chunks and ends mid-stream errors with an error chunk and DONE', async () => {
    let closed = false;
    const client = await createTextCompletionClient(async (command) => {
        if (command === 'get_generation_notification_state') {
            return { enabled: false, backgroundShowsProgressUi: false };
        }
        if (command === 'start_text_completion_stream') {
            return null;
        }
        if (command === 'read_generation_stream') {
            return {
                events: [
                    { type: 'chunk', seq: 1, data: '{"choices":[{"index":0,"text":"Hi"}]}' },
                    { type: 'error', seq: 2, message: 'Ollama: model ran out of memory' },
                ],
                status: 'error',
            };
        }
        if (command === 'close_generation_stream') {
            closed = true;
            return null;
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    const response = await client.generateTextCompletion({
        api_type: 'ollama',
        api_server: 'http://127.0.0.1:11434',
        stream: true,
        type: 'normal',
    });
    assert.equal(response.status, 200);
    const body = await response.text();
    assert.equal(
        body,
        'data: {"choices":[{"index":0,"text":"Hi"}]}\n\n'
        + 'data: {"choices":[{"index":0,"text":"[API Error]\\nOllama: model ran out of memory"}]}\n\n'
        + 'data: [DONE]\n\n',
    );
    assert.equal(closed, true);
});
