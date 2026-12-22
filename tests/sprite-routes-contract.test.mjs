import assert from 'node:assert/strict';
import test from 'node:test';

import {
    deleteSprite,
    listSprites,
    uploadSprite,
    uploadSpritePack,
} from '../src/scripts/tauri/ipc/sprite-ipc.js';

test('listSprites forwards the sprite set and returns native sprites', async () => {
    const calls = [];
    const sprites = await listSprites('Alice/formal', {
        invoke: async (command, args) => {
            calls.push({ command, args });
            return [{ label: 'joy', path: '/characters/Alice/joy.png?t=1' }];
        },
    });

    assert.deepEqual(sprites, [{ label: 'joy', path: '/characters/Alice/joy.png?t=1' }]);
    assert.deepEqual(calls, [{ command: 'list_sprites', args: { dto: { name: 'Alice/formal' } } }]);

    await assert.rejects(() => listSprites(''), /Sprite set name is required/);
});

test('uploadSprite stages, invokes, and cleans up a sprite', async () => {
    const calls = [];
    let cleanups = 0;
    const file = new File([new Uint8Array([1])], 'joy.webp', { type: 'image/webp' });

    const result = await uploadSprite(
        { name: 'Alice', label: 'joy', spriteName: 'joy-1', file },
        {
            materializeUploadFile: async (uploadedFile, options) => {
                assert.equal(uploadedFile.name, 'joy.webp');
                assert.deepEqual(options, { kind: 'sprite', preferredName: 'joy.webp' });
                return {
                    filePath: '/tmp/joy.webp',
                    cleanup: async () => { cleanups += 1; },
                };
            },
            invoke: async (command, args) => {
                calls.push({ command, args });
            },
        },
    );

    assert.deepEqual(result, { ok: true });
    assert.equal(cleanups, 1);
    assert.deepEqual(calls, [{
        command: 'upload_sprite',
        args: {
            dto: {
                name: 'Alice',
                sprite_name: 'joy-1',
                original_filename: 'joy.webp',
                file_path: '/tmp/joy.webp',
            },
        },
    }]);
});

test('uploadSpritePack returns the imported image count and cleans up staged zip', async () => {
    let cleanups = 0;
    const file = new File([new Uint8Array([1])], 'pack.zip', { type: 'application/zip' });

    const result = await uploadSpritePack(
        { name: 'Alice/formal', file },
        {
            materializeUploadFile: async (_file, options) => {
                assert.deepEqual(options, {
                    kind: 'sprite-pack',
                    preferredName: 'pack.zip',
                    preferredExtension: 'zip',
                });
                return {
                    filePath: '/tmp/pack.zip',
                    cleanup: async () => { cleanups += 1; },
                };
            },
            invoke: async (command, args) => {
                assert.equal(command, 'upload_sprite_pack');
                assert.deepEqual(args, { dto: { name: 'Alice/formal', file_path: '/tmp/pack.zip' } });
                return 3;
            },
        },
    );

    assert.deepEqual(result, { ok: true, count: 3 });
    assert.equal(cleanups, 1);
});

test('deleteSprite preserves spriteName fallback to label', async () => {
    const calls = [];
    await deleteSprite(
        { name: 'Alice', label: 'sad' },
        {
            invoke: async (command, args) => calls.push({ command, args }),
        },
    );

    assert.deepEqual(calls, [{
        command: 'delete_sprite',
        args: { dto: { name: 'Alice', sprite_name: 'sad' } },
    }]);
});

test('sprite upload cleanup still runs when the native command fails', async () => {
    let cleanups = 0;
    const file = new File([new Uint8Array([1])], 'joy.png', { type: 'image/png' });

    await assert.rejects(
        uploadSprite(
            { name: 'Alice', label: 'joy', file },
            {
                materializeUploadFile: async () => ({
                    filePath: '/tmp/joy.png',
                    cleanup: async () => { cleanups += 1; },
                }),
                invoke: async () => { throw new Error('upload failed'); },
            },
        ),
        /upload failed/,
    );
    assert.equal(cleanups, 1);
});
