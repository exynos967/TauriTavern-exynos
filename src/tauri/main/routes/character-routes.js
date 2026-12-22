import * as ipc from '../../../scripts/tauri/ipc/character-ipc.js';
import { CHARACTER_CREATE_WARNINGS } from '../services/characters/character-create-service.js';
import { postJson } from './route-helpers.js';

export function registerCharacterRoutes(router, context, { textResponse }) {
    const deps = { context };
    const rename = body => ipc.renameCharacterByAvatar(body, deps);
    postJson(router, '/api/characters/', {
        all: () => ipc.getAllCharactersList(deps),
        get: body => ipc.getCharacterByAvatar(body, deps),
        chats: body => ipc.getCharacterChats(body, deps),
        create: async (body, { url }) => {
            const { avatar, warnings } = await ipc.createCharacter(body, { context, requestUrl: url });
            const response = textResponse(avatar);
            const warning = CHARACTER_CREATE_WARNINGS.AVATAR_IMPORT_FAILED;
            if (warnings.some(item => item.code === warning)) response.headers.set('x-tauritavern-warning', warning);
            return response;
        },
        edit: async (body, { url }) => {
            await ipc.editCharacter(body, { context, requestUrl: url });
            return textResponse('ok');
        },
        'edit-avatar': async (body, { url }) => {
            await ipc.editCharacterAvatar(body, { context, requestUrl: url });
            return textResponse('OK');
        },
        'edit-name': rename,
        rename,
        delete: body => ipc.deleteCharacterByAvatar(body, deps),
        duplicate: body => ipc.duplicateCharacterByAvatar(body, deps),
        'merge-attributes': body => ipc.mergeCharacterAttributes(body, deps),
        import: body => ipc.importCharacterFromForm(body, deps),
        export: async body => {
            const { bytes, contentType, fileName } = await ipc.exportCharacterCard(body, deps);
            return new Response(bytes, { headers: {
                'Content-Type': contentType,
                'Content-Disposition': `attachment; filename="${encodeURI(fileName)}"`,
            } });
        },
    });
}
