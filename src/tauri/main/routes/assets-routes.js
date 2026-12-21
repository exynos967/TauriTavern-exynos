import { getSillyTavernLocale } from '../adapters/st/sillytavern-i18n.js';
import { expectCharacter, stageUrlContent, takeUrlContent } from '../services/files/url-content.js';
import { registerPostShims } from './route-helpers.js';

export function registerAssetsRoutes(router, context, responses) {
    const { textResponse } = responses;

    registerPostShims(router, context, responses, [
        { path: '/api/assets/get', command: 'get_assets_library', map: assets => assets || {} },
        {
            path: '/api/assets/delete',
            command: 'delete_asset',
            args: ({ body }) => ({ category: String(body?.category || ''), filename: String(body?.filename || '') }),
            text: 'OK',
        },
        {
            path: '/api/assets/character',
            command: 'get_character_assets',
            args: ({ url }) => ({
                name: String(url?.searchParams?.get('name') || ''),
                category: String(url?.searchParams?.get('category') || ''),
            }),
            map: assets => assets || [],
        },
    ]);

    router.post('/api/assets/download', async ({ body }) => {
        const url = String(body?.url || '');
        const category = String(body?.category || '');
        if (category === 'character') {
            const card = expectCharacter(await stageUrlContent(context.safeInvoke, url));
            const { bytes, type } = await takeUrlContent(context, card);
            return new Response(bytes, { status: 200, headers: { 'Content-Type': type } });
        }

        await context.safeInvoke('download_asset', {
            url,
            category,
            filename: String(body?.filename || ''),
            locale: getSillyTavernLocale(),
        });
        return textResponse('OK');
    });
}
