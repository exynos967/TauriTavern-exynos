import { captionImage, CaptionRequestError, listMultimodalModels, MULTIMODAL_MODEL_PROVIDERS } from '../../../scripts/tauri/ipc/caption-ipc.js';

export function registerCaptionRoutes(router, context, { jsonResponse }) {
    for (const provider of ['openai', 'google', 'anthropic']) {
        const handle = async ({ body, init }) => {
            try {
                return jsonResponse(await captionImage(provider, body, init, { context }));
            } catch (error) {
                if (!(error instanceof CaptionRequestError)) throw error;
                return jsonResponse(error.payload ?? { error: true, message: error.message }, error.status);
            }
        };
        router.post('/api/' + provider + '/caption-image', handle);
        router.post('/api/caption/' + provider, handle);
    }
    for (const provider of Object.keys(MULTIMODAL_MODEL_PROVIDERS)) {
        const path = provider === 'openrouter' ? '/api/openrouter/models/multimodal'
            : '/api/backends/chat-completions/multimodal-models/' + provider;
        router.post(path, async ({ body }) => jsonResponse(await listMultimodalModels(provider, body, { context })));
    }
}
