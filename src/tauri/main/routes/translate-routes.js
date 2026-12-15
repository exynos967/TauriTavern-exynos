import { getSillyTavernLocale } from '../adapters/st/sillytavern-i18n.js';
import { errorTextResponse } from './route-helpers.js';

function normalizeProvider(wildcard) {
    const value = String(wildcard || '').trim();
    return value ? value.replace(/^\/+/, '').split('/')[0] || '' : '';
}

export function registerTranslateRoutes(router, context, { textResponse }) {
    router.post('/api/translate/*', async ({ body, wildcard }) => {
        const provider = normalizeProvider(wildcard);
        if (!provider) return errorTextResponse('Not found: Missing translate provider', textResponse);
        try {
            const translated = await context.safeInvoke('translate_text', {
                provider,
                body,
                locale: getSillyTavernLocale(),
            });
            return textResponse(translated ?? '');
        } catch (error) {
            return errorTextResponse(error, textResponse);
        }
    });
}
