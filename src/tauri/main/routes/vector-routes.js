import {
    SUPPORTED_VECTOR_ACTIONS, EMBEDDING_MODEL_PROVIDERS, callVectorAction, embedKobold, listEmbeddingModels,
} from '../../../scripts/tauri/ipc/vector-ipc.js';

export function registerVectorRoutes(router, context, { jsonResponse }) {
    const invoke = context.safeInvoke;
    function register(path, run) {
        router.post(path, async ({ body }) => {
            try {
                const value = await run(body);
                return value === undefined ? new Response(null, { status: 204 }) : jsonResponse(value);
            } catch (error) {
                return jsonResponse({ error: true, cause: error.cause, message: error.message }, error.status || 500);
            }
        });
    }
    for (const action of SUPPORTED_VECTOR_ACTIONS) {
        register('/api/vector/' + action, body => callVectorAction(action, body, invoke));
    }
    for (const provider of EMBEDDING_MODEL_PROVIDERS) {
        const path = provider === 'openrouter' ? provider : 'openai/' + provider.replace('_', '-');
        register('/api/' + path + '/models/embedding', body => listEmbeddingModels(provider, body, invoke));
    }
    register('/api/backends/kobold/embed', body => embedKobold(body, invoke));
}
