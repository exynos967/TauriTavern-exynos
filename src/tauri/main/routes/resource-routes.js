import * as ipc from '../../../scripts/tauri/ipc/resource-ipc.js';
import { postJson } from './route-helpers.js';

export function registerResourceRoutes(router, context, { jsonResponse, textResponse }) {
    const deps = { context };
    postJson(router, '/api/', {
        'files/sanitize-filename': async body => ({ fileName: await ipc.sanitizeFileName(body.fileName, deps) }),
        'files/upload': body => ipc.uploadUserFile(body, deps),
        'files/delete': body => ipc.deleteUserFile(body.path, deps),
        'files/verify': body => ipc.verifyUserFile(body.urls, deps),
        'images/upload': body => ipc.uploadUserImage(body, deps),
        'images/list': body => ipc.listUserImages(body, deps),
        'images/list/*': (body, { wildcard }) => {
            if (wildcard && body.folder) return jsonResponse({ error: 'Folder specified in both URL and body' }, 400);
            let folder;
            try {
                folder = decodeURIComponent(wildcard).replace(/^\/+/, '');
            } catch {
                return jsonResponse({ error: 'Invalid folder encoding' }, 400);
            }
            return ipc.listUserImages({ ...body, folder: folder || body.folder }, deps);
        },
        'images/folders': () => ipc.listUserImageFolders(deps),
        'images/delete': body => ipc.deleteUserImage(body.path, deps),
        'avatars/get': async () => (await context.safeInvoke('get_avatars')) ?? [],
        'avatars/upload': (body, { url }) => ipc.uploadAvatar(body, { crop: url.searchParams.get('crop') }, deps),
        'avatars/delete': body => ipc.deleteAvatar(body.avatar, deps),
        'backgrounds/all': () => ipc.listBackgrounds(deps),
        'backgrounds/folders': () => ipc.listBackgroundFolders(deps),
        'backgrounds/upload': async body => textResponse(await ipc.uploadBackground(body, deps)),
        'backgrounds/delete': body => ipc.deleteBackground(body.bg, deps),
        'backgrounds/rename': body => ipc.renameBackground(body, deps),
        'themes/save': body => ipc.saveTheme(body, deps),
        'themes/delete': body => ipc.deleteTheme(body.name, deps),
        'groups/all': () => ipc.getAllGroups(deps),
        'groups/get': async body => (await context.safeInvoke('group_handle', { request: { action: 'get', id: body.id || '' } })) ?? null,
        'groups/create': body => ipc.createGroup(body, deps),
        'groups/edit': body => ipc.editGroup(body, deps),
        'groups/delete': body => ipc.deleteGroup(body.id, deps),
        'image-metadata/all': body => ipc.getAllImageMetadata(body.prefix, deps),
        'image-metadata/folders/get': async () => (await ipc.listBackgroundFolders(deps)).folders,
        'image-metadata/folders/create': body => ipc.createImageFolder(body.name, deps),
        'image-metadata/folders/update': body => ipc.updateImageFolder(body, deps),
        'image-metadata/folders/delete': body => ipc.deleteImageFolder(body.id, deps),
        'image-metadata/folders/set-thumbnails': body => ipc.setImageFolderThumbnails(body.updates, deps),
        'image-metadata/folders/assign': body => ipc.assignImageToFolder(body, deps),
        'image-metadata/folders/unassign': body => ipc.unassignImageFromFolder(body, deps),
    });
}
