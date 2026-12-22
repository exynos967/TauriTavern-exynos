import * as ipc from '../../../scripts/tauri/ipc/assets-ipc.js';
import { postJson } from './route-helpers.js';

export function registerAssetsRoutes(router, context, { textResponse }) {
    const deps = { invoke: context.safeInvoke, adoptStagedFile: context.adoptStagedFile, createByteStream: context.createByteStream };
    postJson(router, '/api/assets/', {
        get: () => ipc.getAssetsLibrary(deps),
        character: (_, { url }) => ipc.getCharacterAssets(Object.fromEntries(url.searchParams), deps),
        delete: async body => {
            await ipc.deleteAsset(body, deps);
            return textResponse('OK');
        },
        download: async body => {
            const result = await ipc.downloadAsset(body, deps);
            return result.ok ? textResponse('OK') : new Response(result.bytes, { headers: { 'Content-Type': result.type } });
        },
    });
}
