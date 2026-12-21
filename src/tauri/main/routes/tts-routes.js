import { getSillyTavernLocale } from '../adapters/st/sillytavern-i18n.js';
import { decodeBase64ToBytes } from '../binary-utils.js';
import { safeResponseStatusText, textResponse } from '../http-utils.js';
import { commandErrorResponse } from '../../../scripts/util/command-error-utils.js';

function normalizeRouteResponse(value) {
    if (!value || typeof value !== 'object' || Array.isArray(value)) {
        return {
            status: 500,
            contentType: 'text/plain; charset=utf-8',
            bodyBase64: '',
            statusText: 'Invalid response',
        };
    }

    const status = Number(value.status);
    const safeStatus = Number.isFinite(status) && status >= 100 && status <= 599 ? status : 500;
    const contentType = String(value.contentType || value.content_type || 'application/octet-stream').trim()
        || 'application/octet-stream';
    const bodyBase64 = String(value.bodyBase64 || value.body_base64 || '');
    const statusText = safeResponseStatusText(value.statusText || value.status_text);

    return {
        status: safeStatus,
        contentType,
        bodyBase64,
        statusText,
    };
}

function createRouteResponse(payload) {
    const response = normalizeRouteResponse(payload);
    const init = {
        status: response.status,
        headers: {
            'Content-Type': response.contentType,
        },
    };

    if (response.statusText) {
        init.statusText = response.statusText;
    }

    return new Response(decodeBase64ToBytes(response.bodyBase64), init);
}

async function handleTtsRoute(context, path, body) {
    try {
        const payload = await context.safeInvoke('tts_handle', {
            path,
            body: body || {},
            locale: getSillyTavernLocale(),
        });

        return createRouteResponse(payload);
    } catch (error) {
        const resolved = commandErrorResponse(error);
        return textResponse(resolved.body, resolved.status, resolved.body);
    }
}

export function registerTtsRoutes(router, context, routes) {
    for (const { path: route } of routes) {
        const path = route.replace(/^\/api\/(?:tts\/)?/, '');
        router.post(route, async ({ body }) => handleTtsRoute(context, path, body));
    }
}
