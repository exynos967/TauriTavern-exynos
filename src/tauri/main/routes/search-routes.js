import { getSillyTavernLocale } from '../adapters/st/sillytavern-i18n.js';

export function registerSearchRoutes(router, context) {
    router.post('/api/search/searxng', async ({ body }) => {
        const html = await context.safeInvoke('search_searxng', { dto: body, locale: getSillyTavernLocale() });
        return new Response(String(html ?? ''), { headers: { 'Content-Type': 'text/html; charset=utf-8' } });
    });
}
