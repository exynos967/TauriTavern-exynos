import { checkChatCompletionStatus, generateChatCompletion } from '../../../scripts/tauri/ipc/ai-generation-ipc.js';
import { parseMaybeJson } from '../http-utils.js';
import { takeFetchRewrite } from '../services/ai/fetch-rewrite-observer.js';
import { copyGenerationPayload } from '../services/ai/generation-sessions.js';

export function registerAiRoutes(router, context) {
    const deps = { context };
    router.post('/api/backends/chat-completions/status', ({ body, input, init }) => checkChatCompletionStatus(
        body,
        { ...init, signal: init?.signal ?? input?.signal },
        deps,
    ));
    router.post('/api/backends/chat-completions/generate', ({ body, input, init }) => {
        const payload = copyGenerationPayload(typeof body === 'string' ? parseMaybeJson(body) : body);
        const fetchRewrite = takeFetchRewrite(init?.headers ?? input?.headers, body, payload);
        return generateChatCompletion(payload, { signal: init?.signal ?? input?.signal, fetchRewrite }, deps);
    }, { body: 'text' });
}
