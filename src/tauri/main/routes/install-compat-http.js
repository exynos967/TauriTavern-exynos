import { commandErrorResponse } from '../../../scripts/util/command-error-utils.js';
import { createInterceptors } from '../interceptors.js';
import { getMethodHint, jsonResponse, textResponse, toUrl } from '../http-utils.js';
import { createRouteRegistry } from '../router.js';
import { isAbortError } from '../kernel/abort-error.js';
import { createTraceIdFactory, DEFAULT_TRACE_HEADER } from '../kernel/tracing/trace.js';

export function registerCompatRoutes(router, context) {
    const responses = { jsonResponse, textResponse };
    const lazy = (matches, load) => router.lazy(matches, async r => {
        const register = await load();
        register(r, context, responses);
    });
    const domain = (...names) => (_, path) => names.some(name => path.startsWith('/api/' + name + '/'));

    lazy((method, path) => (method === 'GET' && ['/version', '/csrf-token'].includes(path))
        || ['/api/ping', '/api/modules', '/api/users/backup'].includes(path),
        async () => (await import('./system-routes.js')).registerSystemRoutes);
    lazy((_, path) => path.startsWith('/proxy/'), async () => (await import('./cors-proxy-routes.js')).registerCorsProxyRoutes);
    lazy(domain('settings', 'presets', 'secrets', 'quick-replies'), async () => (await import('./settings-routes.js')).registerSettingsRoutes);
    lazy(domain('extensions'), async () => (await import('./extensions-routes.js')).registerExtensionRoutes);
    lazy(domain('characters'), async () => (await import('./character-routes.js')).registerCharacterRoutes);
    lazy(domain('chats'), async () => (await import('./chat-routes.js')).registerChatRoutes);
    lazy(domain('backups'), async () => (await import('./backups-routes.js')).registerBackupsRoutes);
    lazy(domain('worldinfo'), async () => (await import('./worldinfo-routes.js')).registerWorldInfoRoutes);
    lazy(domain('files', 'images', 'image-metadata', 'backgrounds', 'avatars', 'themes', 'groups'),
        async () => (await import('./resource-routes.js')).registerResourceRoutes);
    lazy(domain('sprites'), async () => (await import('./sprite-routes.js')).registerSpriteRoutes);
    lazy(domain('assets'), async () => (await import('./assets-routes.js')).registerAssetsRoutes);
    lazy(domain('content'), async () => (await import('./content-routes.js')).registerContentRoutes);
    lazy(domain('search'), async () => (await import('./search-routes.js')).registerSearchRoutes);
    lazy(domain('stats'), async () => (await import('./stats-routes.js')).registerStatsRoutes);
    lazy(domain('translate'), async () => (await import('./translate-routes.js')).registerTranslateRoutes);
    lazy((_, path) => path.startsWith('/api/tokenizers/') || path === '/api/backends/chat-completions/bias',
        async () => (await import('./tokenizer-routes.js')).registerTokenizerRoutes);
    lazy((_, path) => path.startsWith('/api/caption/') || /^\/api\/(openai|google|anthropic)\/caption-image$/.test(path)
        || path.startsWith('/api/backends/chat-completions/multimodal-models/') || path === '/api/openrouter/models/multimodal',
        async () => (await import('./caption-routes.js')).registerCaptionRoutes);
    lazy(domain('backends/chat-completions'), async () => (await import('./ai-routes.js')).registerAiRoutes);
    lazy((_, path) => path.startsWith('/api/vector/') || /^\/api\/(openai\/[^/]+|openrouter)\/models\/embedding$/.test(path) || path === '/api/backends/kobold/embed',
        async () => (await import('./vector-routes.js')).registerVectorRoutes);
    lazy((_, path) => path.startsWith('/api/providers/') || /^\/api\/(openrouter|nanogpt)\/(models\/providers|credits)$/.test(path),
        async () => (await import('./provider-routes.js')).registerProviderRoutes);
    lazy(domain('tts', 'azure', 'google', 'novelai', 'openai', 'speech', 'volcengine', 'minimax'),
        async () => (await import('./tts-routes.js')).registerTtsRoutes);
}

export function installCompatHttp(context, target = globalThis) {
    const router = createRouteRegistry();
    registerCompatRoutes(router, context);
    const nextTraceId = createTraceIdFactory('req');
    const interceptors = createInterceptors({
        toUrl,
        canHandleRequest(url, input, init) {
            const location = target.location;
            const sameOrigin = url.origin === 'null'
                ? url.protocol === location.protocol && url.host === location.host
                : url.origin === location.origin;
            return sameOrigin && router.canHandle(getMethodHint(input, init), url.pathname);
        },
        async routeRequest(url, input, init) {
            const traceId = nextTraceId();
            const path = url.pathname;
            let response;
            try {
                response = await router.handle({
                    url, path, method: getMethodHint(input, init), input, traceId,
                    init: { ...init, signal: init.signal ?? input?.signal, headers: init.headers ?? input?.headers },
                });
                const message = 'Unsupported endpoint: ' + path;
                response ??= jsonResponse({ error: message }, 404, message);
            } catch (error) {
                if (isAbortError(error)) throw error;
                const { body, status } = commandErrorResponse(error);
                response = textResponse(body, error?.status || status, body);
            }
            response.headers.set(DEFAULT_TRACE_HEADER, traceId);
            return response;
        },
    });
    function patch() {
        interceptors.patchFetch(target);
        interceptors.patchJQueryAjax(target);
    }
    patch();
    return patch;
}
