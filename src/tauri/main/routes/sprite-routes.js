import * as ipc from '../../../scripts/tauri/ipc/sprite-ipc.js';
import { ipcDeps } from './route-helpers.js';

export function registerSpriteRoutes(router, context, { jsonResponse, textResponse }) {
    const deps = ipcDeps(context);
    const badRequest = () => textResponse('Bad Request', 400);
    router.get('/api/sprites/get', async ({ url }) => {
        const name = url.searchParams.get('name');
        return name ? jsonResponse(await ipc.listSprites(name, deps)) : badRequest();
    });
    for (const pack of [false, true]) {
        router.post(pack ? '/api/sprites/upload-zip' : '/api/sprites/upload', async ({ body }) => {
            if (!(body instanceof FormData)) return badRequest();
            const file = body.get('avatar');
            const name = body.get('name');
            const label = body.get('label');
            if (!(file instanceof Blob) || !name || (!pack && !label)) return badRequest();
            return jsonResponse(pack ? await ipc.uploadSpritePack({ file, name }, deps)
                : await ipc.uploadSprite({ file, name, label, spriteName: body.get('spriteName') || label }, deps));
        });
    }
    router.post('/api/sprites/delete', async ({ body }) => {
        if (!body?.name || !(body.spriteName || body.label)) return badRequest();
        await ipc.deleteSprite(body, deps);
        return textResponse('OK');
    });
}
