import { createTokenizerIpc, LOCAL_TOKENIZER_MODELS } from '../../../scripts/tauri/ipc/tokenizer-ipc.js';

export function registerTokenizerRoutes(router, context, { jsonResponse }) {
    const ipc = createTokenizerIpc({ invokeFn: context.safeInvoke });
    function register(path, run, model) {
        router.post(path, async ({ body, url }) => {
            try {
                return jsonResponse(await run(model ?? url.searchParams.get('model') ?? '', body));
            } catch (error) {
                if (error instanceof TypeError) return jsonResponse({ error: error.message }, 400);
                throw error;
            }
        });
    }
    register('/api/backends/chat-completions/bias', ipc.computeOpenAiLogitBias);
    register('/api/tokenizers/openai/count', ipc.countOpenAiTokens);
    register('/api/tokenizers/openai/count-batch', ipc.countOpenAiTokenBatch);
    register('/api/tokenizers/openai/count-prefix-batch', ipc.countOpenAiTokenPrefixBatch);
    for (const name of ['openai', ...LOCAL_TOKENIZER_MODELS]) {
        const model = name === 'openai' ? undefined : name;
        const prefix = '/api/tokenizers/' + name;
        register(prefix + '/count-text', (id, body) => ipc.countTextTokens(id, body?.text), model);
        register(prefix + '/encode', (id, body) => ipc.encodeTokens(id, body?.text), model);
        register(prefix + '/decode', (id, body) => ipc.decodeTokens(id, body?.ids), model);
    }
}
