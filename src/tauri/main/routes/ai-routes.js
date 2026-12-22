import { checkChatCompletionStatus, generateChatCompletion } from '../../../scripts/tauri/ipc/ai-generation-ipc.js';

export function registerAiRoutes(router, context) {
    const deps = { context };
    router.post('/api/backends/chat-completions/status', ({ body, init }) => checkChatCompletionStatus(body, init, deps));
    router.post('/api/backends/chat-completions/generate', ({ body, init }) => generateChatCompletion(body, init, deps));
}
