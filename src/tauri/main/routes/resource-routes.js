import { commandErrorStatus, getCommandErrorMessage } from '../../../scripts/util/command-error-utils.js';
import { hasOwn, registerPostShims, withMaterializedUpload } from './route-helpers.js';

function badRequestOrInternal(error, jsonResponse, fallback) {
    if (commandErrorStatus(error) === 400) {
        return jsonResponse({ error: getCommandErrorMessage(error) || fallback }, 400);
    }
    return jsonResponse({ error: fallback }, 500);
}

export function registerResourceRoutes(router, context, responses) {
    const { jsonResponse, textResponse } = responses;
    const invalidateSettings = () => context.invalidateInvokeAll?.('get_sillytavern_settings');

    async function listUserImages(folder, body) {
        if (!folder || String(folder).trim() === '') {
            return jsonResponse({ error: 'No folder specified' }, 400);
        }
        try {
            const images = await context.safeInvoke('user_image_handle', {
                request: {
                    action: 'list',
                    folder,
                    mediaType: body?.type,
                    sortField: body?.sortField,
                    sortOrder: body?.sortOrder,
                },
            });
            return jsonResponse(Array.isArray(images) ? images : []);
        } catch (error) {
            return badRequestOrInternal(error, jsonResponse, 'Unable to retrieve files');
        }
    }

    async function folderPathMutation(action, body) {
        if (!Array.isArray(body?.paths)) {
            return jsonResponse({ error: '"paths" array is required.' }, 400);
        }
        await context.safeInvoke('image_metadata_handle', {
            request: { action, dto: { id: body?.id || '', paths: body.paths } },
        });
        return jsonResponse({ ok: true });
    }

    router.post('/api/files/sanitize-filename', async ({ body }) => {
        const fileName = String(body?.fileName ?? '');
        if (!fileName) return textResponse('No fileName specified', 400);
        const sanitized = await context.safeInvoke('user_file_handle', {
            request: { action: 'sanitize_filename', fileName },
        });
        return jsonResponse({ fileName: String(sanitized ?? '') });
    });

    router.post('/api/files/upload', async ({ body }) => {
        const name = String(body?.name || '').trim();
        const data = String(body?.data || '').trim();
        if (!name) return jsonResponse({ error: 'No upload name specified' }, 400);
        if (!data) return jsonResponse({ error: 'No upload data specified' }, 400);
        return jsonResponse((await context.safeInvoke('user_file_handle', {
            request: { action: 'upload', name, dataBase64: data },
        })) || {});
    });

    router.post('/api/files/delete', async ({ body }) => {
        const path = String(body?.path || '').trim();
        if (!path) return textResponse('No path specified', 400);
        try {
            await context.safeInvoke('user_file_handle', { request: { action: 'delete', path } });
            return jsonResponse({ ok: true });
        } catch (error) {
            if (commandErrorStatus(error) === 404) return textResponse('File not found', 404);
            throw error;
        }
    });

    router.post('/api/files/verify', async ({ body }) => {
        if (!Array.isArray(body?.urls)) return textResponse('No URLs specified', 400);
        const urls = body.urls.map(url => String(url || '').trim()).filter(Boolean);
        const verified = await context.safeInvoke('user_file_handle', { request: { action: 'verify', urls } });
        return jsonResponse(verified && typeof verified === 'object' ? verified : {});
    });

    router.post('/api/images/upload', async ({ body }) => {
        if (!body || typeof body !== 'object' || Array.isArray(body)) {
            return jsonResponse({ error: 'No data provided' }, 400);
        }
        const image = typeof body.image === 'string' ? body.image.trim() : '';
        if (!image) return jsonResponse({ error: 'No image data provided' }, 400);
        try {
            const uploaded = await context.safeInvoke('user_image_handle', {
                request: {
                    action: 'upload',
                    imageBase64: image,
                    format: body.format,
                    filename: body.filename,
                    chName: body.ch_name,
                },
            });
            return jsonResponse(uploaded || {});
        } catch (error) {
            return badRequestOrInternal(error, jsonResponse, 'Failed to save the image');
        }
    });

    router.post('/api/images/list', ({ body }) => listUserImages(body?.folder, body));

    router.post('/api/images/list/*', ({ body, wildcard }) => {
        if (wildcard && body?.folder) {
            return jsonResponse({ error: 'Folder specified in both URL and body' }, 400);
        }
        return listUserImages(wildcard ? wildcard.replace(/^\/+/, '') : (body?.folder ?? ''), body);
    });

    router.post('/api/images/folders', async () => {
        try {
            const folders = await context.safeInvoke('user_image_handle', {
                request: { action: 'list_folders' },
            });
            return jsonResponse(Array.isArray(folders) ? folders : []);
        } catch (error) {
            return badRequestOrInternal(error, jsonResponse, 'Unable to retrieve folders');
        }
    });

    router.post('/api/images/delete', async ({ body }) => {
        const path = String(body?.path || '').trim();
        if (!path) return textResponse('No path specified', 400);
        try {
            await context.safeInvoke('user_image_handle', { request: { action: 'delete', path } });
            return jsonResponse({ ok: true });
        } catch (error) {
            const status = commandErrorStatus(error);
            if (status === 404) return textResponse('File not found', 404);
            if (status === 400) return textResponse(getCommandErrorMessage(error) || 'Invalid path', 400);
            return textResponse('Internal Server Error', 500);
        }
    });

    router.post('/api/avatars/upload', async ({ body, url }) => {
        if (!(body instanceof FormData)) return jsonResponse({ error: 'Expected multipart form data' }, 400);
        const uploaded = (await context.uploadAvatarFromForm(body, url)) || {};
        invalidateSettings();
        return jsonResponse(uploaded);
    });

    router.post('/api/backgrounds/all', async () => {
        const images = await context.safeInvoke('get_all_backgrounds');
        if (!Array.isArray(images)) throw new Error('get_all_backgrounds returned non-array payload');
        return jsonResponse({ images, config: { width: 160, height: 90 } });
    });

    router.post('/api/image-metadata/folders/update', async ({ body }) => {
        const dto = { id: body?.id || '' };
        if (hasOwn(body, 'name')) dto.name = body.name;
        if (hasOwn(body, 'thumbnailFile')) dto.thumbnail_file = body.thumbnailFile;
        else if (hasOwn(body, 'thumbnail_file')) dto.thumbnail_file = body.thumbnail_file;
        return jsonResponse(await context.safeInvoke('image_metadata_handle', {
            request: { action: 'update_folder', dto },
        }));
    });

    router.post('/api/image-metadata/folders/set-thumbnails', async ({ body }) => {
        const updates = body?.updates;
        if (!Array.isArray(updates)) {
            return jsonResponse({ error: '"updates" must be an array of {id, thumbnailFile}.' }, 400);
        }
        const dtoUpdates = [];
        for (const update of updates) {
            const thumbnailFile = hasOwn(update, 'thumbnailFile') ? update.thumbnailFile : update?.thumbnail_file;
            if (!update?.id || typeof thumbnailFile !== 'string') {
                return jsonResponse({ error: '"updates" must be an array of {id, thumbnailFile}.' }, 400);
            }
            dtoUpdates.push({ id: update.id, thumbnail_file: thumbnailFile });
        }
        await context.safeInvoke('image_metadata_handle', {
            request: { action: 'set_folder_thumbnails', dto: { updates: dtoUpdates } },
        });
        return jsonResponse({ ok: true });
    });

    router.post('/api/image-metadata/folders/assign', ({ body }) =>
        folderPathMutation('assign_images', body));
    router.post('/api/image-metadata/folders/unassign', ({ body }) =>
        folderPathMutation('unassign_images', body));

    router.post('/api/backgrounds/upload', async ({ body }) => {
        if (!(body instanceof FormData)) return jsonResponse({ error: 'Expected multipart form data' }, 400);
        const file = body.get('avatar');
        if (!(file instanceof Blob)) return jsonResponse({ error: 'No background file provided' }, 400);
        const rawFilename = file instanceof File ? file.name : 'background.png';
        const uploaded = await withMaterializedUpload(
            context,
            file,
            { kind: 'background', preferredName: rawFilename },
            filePath => context.safeInvoke('upload_background_from_path', { filename: rawFilename, file_path: filePath }),
        );
        return textResponse(String(uploaded || rawFilename));
    });

    registerPostShims(router, context, responses, [
        { path: '/api/avatars/get', command: 'get_avatars', map: avatars => (Array.isArray(avatars) ? avatars : []) },
        { path: '/api/avatars/delete', command: 'delete_avatar', args: ({ body }) => ({ avatar: body?.avatar || '' }), after: invalidateSettings, map: () => ({ result: 'ok' }) },
        { path: '/api/image-metadata/all', command: 'get_all_background_metadata', args: ({ body }) => ({ prefix: typeof body?.prefix === 'string' ? body.prefix : '' }) },
        { path: '/api/backgrounds/folders', command: 'image_metadata_handle', args: () => ({ request: { action: 'get_background_folders' } }) },
        { path: '/api/image-metadata/folders/get', command: 'image_metadata_handle', args: () => ({ request: { action: 'get_background_folders' } }), map: payload => payload.folders },
        { path: '/api/image-metadata/folders/create', command: 'image_metadata_handle', args: ({ body }) => ({ request: { action: 'create_folder', dto: { name: body?.name || '' } } }) },
        { path: '/api/image-metadata/folders/delete', command: 'image_metadata_handle', args: ({ body }) => ({ request: { action: 'delete_folder', dto: { id: body?.id || '' } } }), ok: true },
        { path: '/api/backgrounds/delete', command: 'delete_background', args: ({ body }) => ({ dto: { bg: body?.bg || '' } }), ok: true },
        { path: '/api/backgrounds/rename', command: 'rename_background', args: ({ body }) => ({ dto: { old_bg: body?.old_bg || '', new_bg: body?.new_bg || '' } }), ok: true },
        { path: '/api/themes/save', command: 'save_theme', args: ({ body }) => ({ json: JSON.stringify(body ?? null) }), after: invalidateSettings, ok: true },
        { path: '/api/themes/delete', command: 'delete_theme', args: ({ body }) => ({ dto: { name: body?.name || '' } }), after: invalidateSettings, ok: true },
        { path: '/api/groups/all', command: 'group_handle', args: () => ({ request: { action: 'get_all' } }), map: groups => (Array.isArray(groups) ? groups : []) },
        { path: '/api/groups/get', command: 'group_handle', args: ({ body }) => ({ request: { action: 'get', id: body?.id || '' } }), map: group => group || null },
        { path: '/api/groups/create', command: 'group_handle', args: ({ body }) => ({ request: { action: 'create', dto: body || {} } }), map: created => created || {} },
        { path: '/api/groups/edit', command: 'group_handle', args: ({ body }) => ({ request: { action: 'update', dto: body || {} } }), map: updated => updated || {} },
        { path: '/api/groups/delete', command: 'group_handle', args: ({ body }) => ({ request: { action: 'delete', dto: { id: body?.id || '' } } }), ok: true },
    ]);
}
