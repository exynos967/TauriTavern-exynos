import assert from 'node:assert/strict';
import test from 'node:test';

import {
    assignImageToFolder,
    createGroup,
    createImageFolder,
    deleteAvatar,
    deleteBackground,
    deleteGroup,
    deleteImageFolder,
    deleteTheme,
    deleteUserFile,
    deleteUserImage,
    editGroup,
    getAllGroups,
    getAllImageMetadata,
    listBackgroundFolders,
    listBackgrounds,
    listUserImageFolders,
    listUserImages,
    renameBackground,
    sanitizeFileName,
    saveTheme,
    setImageFolderThumbnails,
    unassignImageFromFolder,
    updateImageFolder,
    uploadAvatar,
    uploadBackground,
    uploadUserFile,
    uploadUserImage,
    verifyUserFile,
} from '../src/scripts/tauri/ipc/resource-ipc.js';
import { setActiveHostContext } from '../src/tauri/main/context/runtime-context.js';

test('listBackgroundFolders preserves upstream folder payload shape', async () => {
    const payload = await listBackgroundFolders({
        invoke: async (command, args) => {
            assert.equal(command, 'image_metadata_handle');
            assert.equal(args.request.action, 'get_background_folders');
            return {
                folders: [{ id: 'folder-1', name: 'Scenes', thumbnailFile: 'a.png' }],
                imageFolderMap: { 'a.png': ['folder-1'] },
            };
        },
    });

    assert.deepEqual(payload, {
        folders: [{ id: 'folder-1', name: 'Scenes', thumbnailFile: 'a.png' }],
        imageFolderMap: { 'a.png': ['folder-1'] },
    });
});

test('listBackgrounds returns { images, config } and rejects non-array payloads', async () => {
    const result = await listBackgrounds({
        invoke: async (command) => {
            assert.equal(command, 'get_all_backgrounds');
            return [{ filename: 'castle.png', isAnimated: false }];
        },
    });

    assert.deepEqual(result, {
        images: [{ filename: 'castle.png', isAnimated: false }],
        config: { width: 160, height: 90 },
    });

    await assert.rejects(
        () => listBackgrounds({ invoke: async () => ({ not: 'an array' }) }),
        /non-array payload/,
    );
});

test('renameBackground and deleteBackground dispatch exact DTOs', async () => {
    const calls = [];
    const invoke = async (command, args) => {
        calls.push({ command, args });
    };

    assert.deepEqual(
        await renameBackground({ oldBg: 'old.png', newBg: 'new.png' }, { invoke }),
        { ok: true },
    );
    assert.deepEqual(
        await renameBackground({ old_bg: 'a.png', new_bg: 'b.png' }, { invoke }),
        { ok: true },
    );
    assert.deepEqual(
        await deleteBackground('new.png', { invoke }),
        { ok: true },
    );

    assert.deepEqual(calls, [
        { command: 'rename_background', args: { dto: { old_bg: 'old.png', new_bg: 'new.png' } } },
        { command: 'rename_background', args: { dto: { old_bg: 'a.png', new_bg: 'b.png' } } },
        { command: 'delete_background', args: { dto: { bg: 'new.png' } } },
    ]);
});

test('getAllImageMetadata, createImageFolder, and deleteImageFolder dispatch exact payloads', async () => {
    const calls = [];
    const invoke = async (command, args) => {
        calls.push({ command, args });
        if (command === 'get_all_background_metadata') {
            return { images: { 'backgrounds/a.png': { width: 1920 } } };
        }
        if (args?.request?.action === 'create_folder') {
            return { id: 'folder-2', name: args.request.dto.name, thumbnailFile: '' };
        }
        return undefined;
    };

    assert.deepEqual(
        await getAllImageMetadata('backgrounds/', { invoke }),
        { images: { 'backgrounds/a.png': { width: 1920 } } },
    );
    assert.deepEqual(
        await createImageFolder('Night Scenes', { invoke }),
        { id: 'folder-2', name: 'Night Scenes', thumbnailFile: '' },
    );
    assert.deepEqual(
        await deleteImageFolder('folder-2', { invoke }),
        { ok: true },
    );

    assert.deepEqual(calls, [
        { command: 'get_all_background_metadata', args: { prefix: 'backgrounds/' } },
        { command: 'image_metadata_handle', args: { request: { action: 'create_folder', dto: { name: 'Night Scenes' } } } },
        { command: 'image_metadata_handle', args: { request: { action: 'delete_folder', dto: { id: 'folder-2' } } } },
    ]);
});

test('updateImageFolder maps thumbnailFile to Rust dto field and supports partial updates', async () => {
    const calls = [];
    const invoke = async (command, args) => {
        calls.push({ command, args });
        const dto = args.request.dto;
        return { id: dto.id, name: dto.name, thumbnailFile: dto.thumbnail_file };
    };

    const updated = await updateImageFolder(
        { id: 'folder-1', name: 'Scenes', thumbnailFile: 'a.png' },
        { invoke },
    );
    await updateImageFolder({ id: 'folder-1', name: 'Renamed Only' }, { invoke });
    await updateImageFolder({ id: 'folder-1', thumbnail_file: 'b.png' }, { invoke });

    assert.deepEqual(updated, { id: 'folder-1', name: 'Scenes', thumbnailFile: 'a.png' });
    assert.deepEqual(calls, [
        {
            command: 'image_metadata_handle',
            args: { request: { action: 'update_folder', dto: { id: 'folder-1', name: 'Scenes', thumbnail_file: 'a.png' } } },
        },
        {
            command: 'image_metadata_handle',
            args: { request: { action: 'update_folder', dto: { id: 'folder-1', name: 'Renamed Only' } } },
        },
        {
            command: 'image_metadata_handle',
            args: { request: { action: 'update_folder', dto: { id: 'folder-1', thumbnail_file: 'b.png' } } },
        },
    ]);
});

test('setImageFolderThumbnails maps batch updates and rejects invalid input', async () => {
    const calls = [];
    const invoke = async (command, args) => {
        calls.push({ command, args });
    };

    const result = await setImageFolderThumbnails(
        [{ id: 'folder-1', thumbnailFile: 'a.png' }],
        { invoke },
    );

    assert.deepEqual(result, { ok: true });
    assert.deepEqual(calls, [{
        command: 'image_metadata_handle',
        args: { request: { action: 'set_folder_thumbnails', dto: { updates: [{ id: 'folder-1', thumbnail_file: 'a.png' }] } } },
    }]);

    await assert.rejects(
        () => setImageFolderThumbnails(/** @type {any} */ ('invalid'), {
            invoke: async () => {
                throw new Error('invoke should not be called');
            },
        }),
        (err) => err.status === 400 && err.message === '"updates" must be an array of {id, thumbnailFile}.',
    );
});

test('assignImageToFolder and unassignImageFromFolder validate paths and dispatch mutations', async () => {
    const calls = [];
    const invoke = async (command, args) => {
        calls.push({ command, args });
    };

    await assert.rejects(
        () => assignImageToFolder(/** @type {any} */ ({ id: 'folder-1', paths: 'backgrounds/a.png' }), {
            invoke: async () => {
                throw new Error('invoke should not be called');
            },
        }),
        (err) => err.status === 400 && err.message === '"paths" array is required.',
    );

    assert.deepEqual(
        await assignImageToFolder({ id: 'folder-1', paths: ['backgrounds/a.png'] }, { invoke }),
        { ok: true },
    );
    assert.deepEqual(
        await unassignImageFromFolder({ id: 'folder-1', paths: ['backgrounds/a.png'] }, { invoke }),
        { ok: true },
    );

    assert.deepEqual(calls, [
        { command: 'image_metadata_handle', args: { request: { action: 'assign_images', dto: { id: 'folder-1', paths: ['backgrounds/a.png'] } } } },
        { command: 'image_metadata_handle', args: { request: { action: 'unassign_images', dto: { id: 'folder-1', paths: ['backgrounds/a.png'] } } } },
    ]);
});

test('uploadBackground leaves filename sanitization to Rust storage boundary and guarantees cleanup', async () => {
    const calls = [];
    const cleanupCalls = [];
    const body = new FormData();
    body.append('avatar', new File(['image'], 'CON ', { type: 'image/png' }));

    const uploaded = await uploadBackground(body, {
        async materializeUploadFile(file, options) {
            calls.push({ command: 'materializeUploadFile', fileName: file.name, options });
            return {
                filePath: '/tmp/staged-background',
                cleanup: async () => {
                    cleanupCalls.push('cleanup');
                },
            };
        },
        async invoke(command, args) {
            calls.push({ command, args });
            assert.notEqual(command, 'user_file_handle');
            assert.equal(command, 'upload_background_from_path');
            assert.deepEqual(args, {
                filename: 'CON ',
                file_path: '/tmp/staged-background',
            });
            return 'CON';
        },
    });

    assert.equal(uploaded, 'CON');
    assert.deepEqual(cleanupCalls, ['cleanup']);
    assert.deepEqual(calls, [
        {
            command: 'materializeUploadFile',
            fileName: 'CON ',
            options: { kind: 'background', preferredName: 'CON ' },
        },
        {
            command: 'upload_background_from_path',
            args: { filename: 'CON ', file_path: '/tmp/staged-background' },
        },
    ]);

    // Cleanup must still run when invoke throws.
    let failedCleanupCount = 0;
    await assert.rejects(
        () => uploadBackground(body, {
            async materializeUploadFile() {
                return {
                    filePath: '/tmp/staged-background-err',
                    cleanup: async () => {
                        failedCleanupCount += 1;
                    },
                };
            },
            async invoke() {
                throw new Error('disk full');
            },
        }),
        /disk full/,
    );
    assert.equal(failedCleanupCount, 1);
});

test('uploadAvatar and deleteAvatar preserve staged upload, crop parsing, and settings invalidation', async () => {
    const invalidated = [];
    const calls = [];
    const formData = new FormData();
    formData.append('avatar', new File(['png'], 'hero.png', { type: 'image/png' }));
    formData.append('overwrite_name', 'hero.png');

    // Direct staged fallback path with crop
    let cleaned = 0;
    const uploadResult = await uploadAvatar(
        formData,
        { crop: { x: 1.4, y: 2.6, width: 100, height: 120, want_resize: true } },
        {
            async materializeUploadFile(file, options) {
                calls.push({ command: 'materializeUploadFile', fileName: file.name, options });
                return {
                    filePath: '/tmp/staged-avatar',
                    cleanup: async () => {
                        cleaned += 1;
                    },
                };
            },
            async invoke(command, args) {
                calls.push({ command, args });
                return { path: 'hero.png' };
            },
            invalidateAll(command) {
                invalidated.push(command);
            },
        },
    );

    assert.deepEqual(uploadResult, { path: 'hero.png' });
    assert.equal(cleaned, 1);
    assert.deepEqual(calls, [
        { command: 'materializeUploadFile', fileName: 'hero.png', options: { kind: 'user-avatar', preferredName: 'hero.png' } },
        {
            command: 'upload_avatar',
            args: {
                file_path: '/tmp/staged-avatar',
                overwrite_name: 'hero.png',
                crop: { x: 1, y: 3, width: 100, height: 120, want_resize: true },
            },
        },
    ]);

    // deleteAvatar invalidates get_sillytavern_settings
    const deleteResult = await deleteAvatar('hero.png', {
        invoke: async (command, args) => {
            calls.push({ command, args });
        },
        invalidateAll: (command) => invalidated.push(command),
    });

    assert.deepEqual(deleteResult, { result: 'ok' });
    assert.deepEqual(calls.at(-1), { command: 'delete_avatar', args: { avatar: 'hero.png' } });
    assert.deepEqual(invalidated, ['get_sillytavern_settings', 'get_sillytavern_settings']);
});

test('saveTheme and deleteTheme invalidate get_sillytavern_settings', async () => {
    const calls = [];
    const invalidated = [];
    const deps = {
        invoke: async (command, args) => {
            calls.push({ command, args });
        },
        invalidateAll: (command) => {
            invalidated.push(command);
        },
    };

    assert.deepEqual(await saveTheme({ name: 'Dark', blur_strength: 5 }, deps), { ok: true });
    assert.deepEqual(await deleteTheme('Dark', deps), { ok: true });

    assert.deepEqual(calls, [
        { command: 'save_theme', args: { json: JSON.stringify({ name: 'Dark', blur_strength: 5 }) } },
        { command: 'delete_theme', args: { dto: { name: 'Dark' } } },
    ]);
    assert.deepEqual(invalidated, ['get_sillytavern_settings', 'get_sillytavern_settings']);
});

test('Files and Images IPC functions validate inputs, dispatch commands, and map errors', async () => {
    const calls = [];
    const invoke = async (command, args) => {
        calls.push({ command, args });
        const action = args?.request?.action;
        if (command === 'user_file_handle') {
            if (action === 'sanitize_filename') return 'safe_name.txt';
            if (action === 'upload') return { path: 'user/files/safe_name.txt' };
            if (action === 'verify') return { 'user/files/a.txt': true, 'user/files/b.txt': false };
            if (action === 'delete' && args.request.path === 'missing.txt') {
                throw { NotFound: 'missing' };
            }
            return null;
        }
        if (command === 'user_image_handle') {
            if (action === 'upload') return { path: 'user/images/Alice/pic.png' };
            if (action === 'list') return ['pic.png'];
            if (action === 'list_folders') return ['Alice'];
            if (action === 'delete' && args.request.path === 'missing.png') {
                throw { NotFound: 'missing' };
            }
            if (action === 'delete' && args.request.path === '../evil.png') {
                throw { BadRequest: 'Traversal rejected' };
            }
            return null;
        }
        return null;
    };

    assert.equal(await sanitizeFileName('a/b.txt', { invoke }), 'safe_name.txt');
    assert.deepEqual(await uploadUserFile({ name: 'note.txt', data: 'aGVsbG8=' }, { invoke }), { path: 'user/files/safe_name.txt' });
    assert.deepEqual(await verifyUserFile([' user/files/a.txt ', '', 'user/files/b.txt'], { invoke }), {
        'user/files/a.txt': true,
        'user/files/b.txt': false,
    });
    assert.deepEqual(await deleteUserFile('user/files/a.txt', { invoke }), { ok: true });
    await assert.rejects(
        () => deleteUserFile('missing.txt', { invoke }),
        (err) => err.status === 404 && err.message === 'File not found',
    );

    assert.deepEqual(
        await uploadUserImage({ image: 'Zm9v', format: 'png', filename: 'pic', ch_name: 'Alice' }, { invoke }),
        { path: 'user/images/Alice/pic.png' },
    );
    assert.deepEqual(
        await listUserImages({ folder: 'Alice', sortField: 'name', sortOrder: 'asc', type: 3 }, { invoke }),
        ['pic.png'],
    );
    assert.deepEqual(await listUserImageFolders({ invoke }), ['Alice']);
    assert.deepEqual(await deleteUserImage('user/images/Alice/pic.png', { invoke }), { ok: true });
    await assert.rejects(
        () => deleteUserImage('missing.png', { invoke }),
        (err) => err.status === 404 && err.message === 'File not found',
    );
    await assert.rejects(
        () => deleteUserImage('../evil.png', { invoke }),
        (err) => err.status === 400 && err.message === 'Traversal rejected',
    );

    assert.equal(calls.length, 11);
});

test('Groups IPC functions dispatch group_handle actions with exact payloads', async () => {
    const calls = [];
    const invoke = async (command, args) => {
        calls.push({ command, args });
        const action = args?.request?.action;
        if (action === 'get_all') return [{ id: 'g1', name: 'Party' }];
        if (action === 'create') return { id: 'g2', ...args.request.dto };
        if (action === 'update') return { ...args.request.dto };
        return undefined;
    };

    assert.deepEqual(await getAllGroups({ invoke }), [{ id: 'g1', name: 'Party' }]);
    assert.deepEqual(await createGroup({ name: 'New Group' }, { invoke }), { id: 'g2', name: 'New Group' });
    assert.deepEqual(await editGroup({ id: 'g2', name: 'Renamed Group' }, { invoke }), { id: 'g2', name: 'Renamed Group' });
    assert.deepEqual(await deleteGroup('g2', { invoke }), { ok: true });

    assert.deepEqual(calls, [
        { command: 'group_handle', args: { request: { action: 'get_all' } } },
        { command: 'group_handle', args: { request: { action: 'create', dto: { name: 'New Group' } } } },
        { command: 'group_handle', args: { request: { action: 'update', dto: { id: 'g2', name: 'Renamed Group' } } } },
        { command: 'group_handle', args: { request: { action: 'delete', dto: { id: 'g2' } } } },
    ]);
});

test('uses singleton active host context when deps are omitted', async () => {
    const calls = [];
    const invalidated = [];
    const formData = new FormData();
    formData.append('avatar', new File(['img'], 'user.png', { type: 'image/png' }));

    setActiveHostContext(/** @type {any} */ ({
        safeInvoke: async (command, args) => {
            calls.push({ command, args });
            return [{ id: 'g1' }];
        },
        invalidateInvokeAll: (command) => {
            invalidated.push(command);
        },
        uploadAvatarFromForm: async (body, url) => {
            calls.push({ command: 'uploadAvatarFromForm', hasAvatar: body.has('avatar'), crop: url.searchParams.get('crop') });
            return { path: 'user.png' };
        },
    }));

    try {
        assert.deepEqual(await getAllGroups(), [{ id: 'g1' }]);
        assert.deepEqual(await uploadAvatar(formData, { crop: { x: 0, y: 0, width: 64, height: 64 } }), { path: 'user.png' });
    } finally {
        setActiveHostContext(null);
    }

    assert.deepEqual(calls, [
        { command: 'group_handle', args: { request: { action: 'get_all' } } },
        {
            command: 'uploadAvatarFromForm',
            hasAvatar: true,
            crop: JSON.stringify({ x: 0, y: 0, width: 64, height: 64 }),
        },
    ]);
    assert.deepEqual(invalidated, ['get_sillytavern_settings']);
});
