import { formText, withMaterializedUpload } from './route-helpers.js';

export function registerSpriteRoutes(router, context, { jsonResponse, textResponse }) {
    router.get('/api/sprites/get', async ({ url }) => {
        const name = String(url.searchParams.get('name') || '');
        if (!name) return textResponse('Bad Request', 400);
        return jsonResponse((await context.safeInvoke('list_sprites', { dto: { name } })) || []);
    });

    router.post('/api/sprites/upload', async ({ body }) => {
        if (!(body instanceof FormData)) return textResponse('Bad Request', 400);
        const file = body.get('avatar');
        const name = formText(body, 'name');
        const label = formText(body, 'label');
        const spriteName = formText(body, 'spriteName') || label;
        if (!(file instanceof Blob) || !name || !label) return textResponse('Bad Request', 400);

        const originalFilename = file instanceof File && file.name ? file.name : 'sprite.bin';
        await withMaterializedUpload(
            context,
            file,
            { kind: 'sprite', preferredName: originalFilename },
            filePath => context.safeInvoke('upload_sprite', {
                dto: { name, sprite_name: spriteName, original_filename: originalFilename, file_path: filePath },
            }),
        );
        return jsonResponse({ ok: true });
    });

    router.post('/api/sprites/upload-zip', async ({ body }) => {
        if (!(body instanceof FormData)) return textResponse('Bad Request', 400);
        const file = body.get('avatar');
        const name = formText(body, 'name');
        if (!(file instanceof Blob) || !name) return textResponse('Bad Request', 400);

        const originalFilename = file instanceof File && file.name ? file.name : 'sprites.zip';
        const count = await withMaterializedUpload(
            context,
            file,
            { kind: 'sprite-pack', preferredName: originalFilename, preferredExtension: 'zip' },
            filePath => context.safeInvoke('upload_sprite_pack', { dto: { name, file_path: filePath } }),
        );
        return jsonResponse({ ok: true, count: Number(count) || 0 });
    });

    router.post('/api/sprites/delete', async ({ body }) => {
        const name = String(body?.name || '');
        const spriteName = String(body?.spriteName || body?.label || '');
        if (!name || !spriteName) return textResponse('Bad Request', 400);
        await context.safeInvoke('delete_sprite', { dto: { name, sprite_name: spriteName } });
        return textResponse('OK');
    });
}
