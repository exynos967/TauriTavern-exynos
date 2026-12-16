import { registerSystemRoutes } from './system-routes.js';
import { registerSettingsRoutes } from './settings-routes.js';
import { registerExtensionRoutes } from './extensions-routes.js';
import { registerResourceRoutes } from './resource-routes.js';
import { registerCharacterRoutes } from './character-routes.js';
import { registerChatRoutes } from './chat-routes.js';
import { registerBackupsRoutes } from './backups-routes.js';
import { registerAiRoutes } from './ai-routes.js';
import { registerTextCompletionRoutes } from './text-completion-routes.js';
import { createGenerationSessions } from '../services/ai/generation-sessions.js';
import { registerTokenizerRoutes } from './tokenizer-routes.js';
import { registerProviderRoutes } from './provider-routes.js';
import { registerSearchRoutes } from './search-routes.js';
import { registerStatsRoutes } from './stats-routes.js';
import { registerWorldInfoRoutes } from './worldinfo-routes.js';
import { registerContentRoutes } from './content-routes.js';

export const TTS_POST_ROUTES = [
    '/api/azure/list',
    '/api/azure/generate',
    '/api/google/list-voices',
    '/api/google/generate-voice',
    '/api/google/list-native-voices',
    '/api/google/generate-native-tts',
    '/api/novelai/generate-voice',
    '/api/openai/generate-voice',
    '/api/openai/custom/generate-voice',
    '/api/openai/electronhub/models',
    '/api/openai/electronhub/generate-voice',
    '/api/openai/chutes/generate-voice',
    '/api/speech/elevenlabs/voices',
    '/api/speech/elevenlabs/voice-settings',
    '/api/speech/elevenlabs/synthesize',
    '/api/speech/elevenlabs/history',
    '/api/speech/elevenlabs/history-audio',
    '/api/speech/elevenlabs/voices/add',
    '/api/speech/pollinations/voices',
    '/api/speech/pollinations/generate',
    '/api/volcengine/generate-voice',
    '/api/tts/grok/voices',
    '/api/tts/grok/generate',
    '/api/tts/mimo/generate',
    '/api/minimax/generate-voice',
].map(path => ({ method: 'POST', path }));

const VECTOR_POST_ROUTES = [
    '/api/vector/*',
    '/api/openai/chutes/models/embedding',
    '/api/openai/nanogpt/models/embedding',
    '/api/openai/siliconflow/models/embedding',
    '/api/openai/workers-ai/models/embedding',
    '/api/openrouter/models/embedding',
    '/api/backends/kobold/embed',
].map(path => ({ method: 'POST', path }));

export function registerRoutes(router, context, responses) {
    const generation = createGenerationSessions(context);

    registerSystemRoutes(router, context, responses);
    registerSettingsRoutes(router, context, responses);
    registerExtensionRoutes(router, context, responses);
    registerResourceRoutes(router, context, responses);
    registerCharacterRoutes(router, context, responses);
    registerChatRoutes(router, context, responses);
    registerBackupsRoutes(router, context, responses);
    registerContentRoutes(router, context, responses);
    registerWorldInfoRoutes(router, context, responses);
    registerAiRoutes(router, context, responses, generation);
    registerTextCompletionRoutes(router, context, responses, generation);
    registerTokenizerRoutes(router, context, responses);
    registerProviderRoutes(router, context, responses);
    registerSearchRoutes(router, context, responses);
    registerStatsRoutes(router, context, responses);

    // Cold-path third-party / optional routes load lazily on first prefix hit so
    // startup bundles stay lean while preserving 100% of `/api/*` and `/proxy/*` contracts.
    router.lazy(
        [
            { method: 'POST', path: '/api/assets/get' },
            { method: 'POST', path: '/api/assets/delete' },
            { method: 'POST', path: '/api/assets/character' },
            { method: 'POST', path: '/api/assets/download' },
        ],
        async r => (await import('./assets-routes.js')).registerAssetsRoutes(r, context, responses),
    );
    router.lazy(
        [{ method: 'POST', path: '/api/sd/*' }],
        async r => (await import('./sd-routes.js')).registerSdRoutes(r, context, responses),
    );
    router.lazy(
        [{ method: 'POST', path: '/api/translate/*' }],
        async r => (await import('./translate-routes.js')).registerTranslateRoutes(r, context, responses),
    );
    router.lazy(
        TTS_POST_ROUTES,
        async r => (await import('./tts-routes.js')).registerTtsRoutes(r, context, TTS_POST_ROUTES),
    );
    router.lazy(
        VECTOR_POST_ROUTES,
        async r => (await import('./vector-routes.js')).registerVectorRoutes(r, context, responses),
    );
    router.lazy(
        [
            { method: 'GET', path: '/api/sprites/get' },
            { method: 'POST', path: '/api/sprites/upload' },
            { method: 'POST', path: '/api/sprites/upload-zip' },
            { method: 'POST', path: '/api/sprites/delete' },
        ],
        async r => (await import('./sprite-routes.js')).registerSpriteRoutes(r, context, responses),
    );
    router.lazy(
        [{ method: '*', path: '/proxy/*', body: 'none' }],
        async r => (await import('./cors-proxy-routes.js')).registerCorsProxyRoutes(r, context),
    );
}
