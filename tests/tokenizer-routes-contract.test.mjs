import assert from 'node:assert/strict';
import test from 'node:test';

import { getSillyTavernLocale } from '../src/tauri/main/adapters/st/sillytavern-i18n.js';
import {
    LOCAL_TOKENIZER_MODELS,
    computeOpenAiLogitBias,
    countOpenAiTokenBatch,
    countOpenAiTokenPrefixBatch,
    countOpenAiTokens,
    countTextTokens,
    createTokenizerIpc,
    decodeTokens,
    encodeRemoteTextgenTokens,
    encodeTokens,
    isLocalTokenizerModel,
} from '../src/scripts/tauri/ipc/tokenizer-ipc.js';

const EXPECTED_LOCAL_TOKENIZERS = [
    'gpt2',
    'llama',
    'nerdstash',
    'nerdstash_v2',
    'mistral',
    'yi',
    'claude',
    'llama3',
    'gemma',
    'jamba',
    'qwen2',
    'command-r',
    'command-a',
    'nemo',
    'deepseek',
];

function withSilencedConsole(method, fn) {
    const original = console[method];
    console[method] = () => {};
    return Promise.resolve().then(fn).finally(() => {
        console[method] = original;
    });
}

test('LOCAL_TOKENIZER_MODELS exposes all 15 local models and membership helper', () => {
    assert.deepEqual([...LOCAL_TOKENIZER_MODELS], EXPECTED_LOCAL_TOKENIZERS);
    for (const model of EXPECTED_LOCAL_TOKENIZERS) {
        assert.equal(isLocalTokenizerModel(model), true);
    }
    assert.equal(isLocalTokenizerModel('gpt-4o'), false);
    assert.equal(isLocalTokenizerModel(null), false);
});

test('OpenAI batch IPC preserves message fields and warms an empty batch', async () => {
    const capturedDtos = [];
    const ipc = createTokenizerIpc({
        async invokeFn(command, { dto }) {
            assert.equal(command, 'count_openai_tokens_batch');
            capturedDtos.push(dto);
            return { token_counts: dto.requests.map(() => 7), fallback: false };
        },
    });
    const message = {
        role: 'assistant',
        content: 'hi',
        experimental_field: ['kept'],
    };

    const result = await ipc.countOpenAiTokenBatch('gpt-4o', [message]);
    assert.deepEqual(result, { token_counts: [7], fallback: false });
    assert.deepEqual(capturedDtos[0].requests[0].messages[0], message);

    const warmResult = await ipc.countOpenAiTokenBatch('gpt-4o', []);
    assert.deepEqual(warmResult, { token_counts: [], fallback: false });
    assert.deepEqual(capturedDtos[1], { model: 'gpt-4o', requests: [] });
});

test('OpenAI token count broker coalesces concurrent single and batch requests and splits over maxBatchRequests', async () => {
    const capturedDtos = [];
    const ipc = createTokenizerIpc({
        maxBatchRequests: 3,
        async invokeFn(command, { dto }) {
            assert.equal(command, 'count_openai_tokens_batch');
            capturedDtos.push(dto);
            return {
                token_counts: dto.requests.map((_, idx) => (capturedDtos.length * 10) + idx + 1),
                fallback: false,
            };
        },
    });

    const single = ipc.countOpenAiTokens('gpt-4o', [{ role: 'user', content: 'a' }]);
    const batch = ipc.countOpenAiTokenBatch('gpt-4o', [
        { role: 'user', content: 'b' },
        { role: 'assistant', content: 'c' },
    ]);
    const overflow = ipc.countOpenAiTokens('gpt-4o', [{ role: 'user', content: 'd' }]);

    const [singleResult, batchResult, overflowResult] = await Promise.all([single, batch, overflow]);
    assert.deepEqual(singleResult, { token_count: 11 });
    assert.deepEqual(batchResult, { token_counts: [12, 13], fallback: false });
    assert.deepEqual(overflowResult, { token_count: 21 });
    assert.equal(capturedDtos.length, 2);
    assert.equal(capturedDtos[0].requests.length, 3);
    assert.equal(capturedDtos[1].requests.length, 1);

    await assert.rejects(
        () => ipc.countOpenAiTokens('gpt-4o', /** @type {any} */ ({ role: 'user' })),
        /OpenAI token count body must be an array/,
    );
    await assert.rejects(
        () => ipc.countOpenAiTokenBatch('gpt-4o', /** @type {any} */ ('invalid')),
        /OpenAI token count batch body must be an array/,
    );
});

test('OpenAI prefix IPC preserves compact parts, normalizes stop_at, and rejects invalid bodies', async () => {
    const capturedDtos = [];
    const invokeFn = async (command, { dto }) => {
        assert.equal(command, 'count_openai_token_prefixes');
        capturedDtos.push(dto);
        return { token_counts: [8, 13] };
    };

    const result = await countOpenAiTokenPrefixBatch(
        'gpt-4o',
        { base: 'base', suffixes: [' one', ' two'], stop_at: 12 },
        invokeFn,
    );
    assert.deepEqual(result, { token_counts: [8, 13] });
    assert.deepEqual(capturedDtos[0], {
        model: 'gpt-4o',
        base: 'base',
        suffixes: [' one', ' two'],
        stop_at: 12,
    });

    await countOpenAiTokenPrefixBatch(
        'gpt-4o',
        { base: 'base', suffixes: [' a'], stopAt: -5 },
        invokeFn,
    );
    assert.equal(capturedDtos[1].stop_at, null);

    await assert.rejects(
        () => countOpenAiTokenPrefixBatch(
            'gpt-4o',
            /** @type {any} */ ({ base: 42, suffixes: ['valid', 7] }),
            invokeFn,
        ),
        /OpenAI token prefix count body must contain a string base and string suffixes/,
    );
    assert.equal(capturedDtos.length, 2);
});

test('Text count IPC counts plain text with each local tokenizer and OpenAI model', async () => {
    const capturedDtos = [];
    const invokeFn = async (command, { dto }) => {
        assert.equal(command, 'count_text_tokens');
        capturedDtos.push(dto);
        return { count: 5, fallback: false };
    };

    for (const model of EXPECTED_LOCAL_TOKENIZERS) {
        const result = await countTextTokens(model, 'hello', invokeFn);
        assert.deepEqual(result, { count: 5, fallback: false });
    }
    const openaiResult = await countTextTokens('gpt-4o', 'hello', invokeFn);
    assert.deepEqual(openaiResult, { count: 5, fallback: false });

    const undefinedTextResult = await countTextTokens('gpt2', undefined, invokeFn);
    assert.deepEqual(undefinedTextResult, { count: 5, fallback: false });

    assert.deepEqual(capturedDtos, [
        ...EXPECTED_LOCAL_TOKENIZERS.map(model => ({ model, text: 'hello' })),
        { model: 'gpt-4o', text: 'hello' },
        { model: 'gpt2', text: '' },
    ]);

    await withSilencedConsole('warn', async () => {
        await assert.rejects(
            () => countTextTokens('claude', 'hello', async () => {
                throw new Error('model unavailable');
            }),
            /model unavailable/,
        );
    });
});

test('Tokenizer codec IPC rejects invalid text and token ids before invoke and normalizes defaults', async () => {
    const calls = [];
    const invokeFn = async (command, args) => {
        calls.push({ command, args });
        if (command === 'encode_tokens') {
            return { ids: [1, 2], count: 2, chunks: ['a', 'b'] };
        }
        return { text: '', chunks: [] };
    };

    await assert.rejects(
        () => encodeTokens('gpt2', /** @type {any} */ (42), invokeFn),
        /Tokenizer encode body must contain text as a string/,
    );
    await assert.rejects(
        () => countTextTokens('gpt2', /** @type {any} */ (42), invokeFn),
        /Tokenizer count body must contain text as a string/,
    );
    await assert.rejects(
        () => decodeTokens('gpt2', [0, -1, 0x1_0000_0000], invokeFn),
        /Tokenizer decode body must contain non-negative 32-bit integer ids/,
    );
    assert.equal(calls.length, 0);

    assert.deepEqual(await encodeTokens('gpt2', undefined, invokeFn), {
        ids: [1, 2],
        count: 2,
        chunks: ['a', 'b'],
    });
    assert.deepEqual(await decodeTokens('gpt2', undefined, invokeFn), {
        text: '',
        chunks: [],
    });
    assert.deepEqual(calls, [
        { command: 'encode_tokens', args: { dto: { model: 'gpt2', text: '' } } },
        { command: 'decode_tokens', args: { dto: { model: 'gpt2', ids: [] } } },
    ]);
});

test('Tokenizer encode/decode operational failures preserve upstream empty results and expose the error', async () => {
    const failingInvoke = async () => {
        throw new Error('model unavailable');
    };

    await withSilencedConsole('error', async () => {
        assert.deepEqual(await encodeTokens('nerdstash_v2', 'hello', failingInvoke), {
            ids: [],
            count: 0,
            chunks: [],
            error: 'model unavailable',
        });

        assert.deepEqual(await decodeTokens('nerdstash_v2', [1, 2], failingInvoke), {
            text: '',
            chunks: [],
            error: 'model unavailable',
        });
    });
});

test('Remote text completion tokenization keeps the count and fails as upstream does', async () => {
    let failure = null;
    const calls = [];
    const invokeFn = async (command, args) => {
        assert.equal(command, 'encode_text_completion_tokens');
        calls.push(args);
        if (failure) {
            throw failure;
        }
        return { count: 2, ids: [15043, 3186] };
    };
    const params = { text: 'Hello world', api_type: 'koboldcpp', url: 'http://127.0.0.1:5001' };

    const tokens = await encodeRemoteTextgenTokens(params, invokeFn);
    assert.deepEqual(tokens, { count: 2, ids: [15043, 3186], fallback: false });
    assert.deepEqual(calls[0], { dto: params, locale: getSillyTavernLocale() });

    failure = { Unauthorized: 'KoboldCpp endpoint rejected the API key' };
    await withSilencedConsole('warn', async () => {
        const failed = await encodeRemoteTextgenTokens(params, invokeFn);
        assert.deepEqual(failed, { error: true });
    });
});

test('OpenAI logit bias IPC normalizes entries and falls back to empty map on error', async () => {
    const calls = [];
    const invokeFn = async (command, args) => {
        assert.equal(command, 'build_openai_logit_bias');
        calls.push(args);
        return { '15339': -50 };
    };

    const entries = [{ text: 'hello', value: -50 }];
    assert.deepEqual(await computeOpenAiLogitBias('gpt-4o', entries, invokeFn), { '15339': -50 });
    assert.deepEqual(calls[0], { dto: { model: 'gpt-4o', entries } });

    assert.deepEqual(await computeOpenAiLogitBias('', undefined, invokeFn), { '15339': -50 });
    assert.deepEqual(calls[1], { dto: { model: '', entries: [] } });

    await withSilencedConsole('error', async () => {
        assert.deepEqual(
            await computeOpenAiLogitBias('gpt-4o', entries, async () => {
                throw new Error('bias failed');
            }),
            {},
        );
    });
});

test('Default top-level tokenizer IPC functions route through hostInvoke when window.__TAURITAVERN__ is installed', async () => {
    const calls = [];
    const previousWindow = globalThis.window;
    globalThis.window = /** @type {any} */ ({
        __TAURITAVERN__: {
            invoke: {
                async safeInvoke(command, args) {
                    calls.push({ command, args });
                    if (command === 'count_openai_tokens_batch') {
                        return { token_counts: [4], fallback: false };
                    }
                    return { count: 3, fallback: false };
                },
            },
        },
    });

    try {
        assert.deepEqual(await countTextTokens('gpt2', 'abc'), { count: 3, fallback: false });
        assert.deepEqual(await countOpenAiTokens('gpt-4o', [{ role: 'user', content: 'abc' }]), { token_count: 4 });
        assert.deepEqual(await countOpenAiTokenBatch('gpt-4o', [{ role: 'user', content: 'xyz' }]), {
            token_counts: [4],
            fallback: false,
        });
        assert.equal(calls.length, 3);
    } finally {
        if (previousWindow === undefined) {
            delete globalThis.window;
        } else {
            globalThis.window = previousWindow;
        }
    }
});
