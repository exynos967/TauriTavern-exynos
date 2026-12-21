import { getSillyTavernLocale } from '../adapters/st/sillytavern-i18n.js';
import { errorTextResponse } from './route-helpers.js';

export function registerSearchRoutes(router, context, { textResponse }) {
    router.post('/api/search/searxng', async ({ body }) => {
        try {
            const html = await context.safeInvoke('search_searxng', {
                dto: body,
                locale: getSillyTavernLocale(),
            });
            return new Response(String(html ?? ''), {
                headers: { 'Content-Type': 'text/html; charset=utf-8' },
            });
        } catch (error) {
            return errorTextResponse(error, textResponse);
        }
    });
}
