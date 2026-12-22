import assert from 'node:assert/strict';
import test from 'node:test';

import { getSillyTavernLocale } from '../src/tauri/main/adapters/st/sillytavern-i18n.js';
import {
    deleteAsset,
    downloadAsset,
    getAssetsLibrary,
    getCharacterAssets,
} from '../src/scripts/tauri/ipc/assets-ipc.js';

test('getAssetsLibrary forwards to the native asset library command', async () => {
    const calls = [];
    const result = await getAssetsLibrary({
        invoke: async (command, args) => {
            calls.push({ command, args });
            return { bgm: ['assets/bgm/theme.mp3'], vrm: { model: [], animation: [] } };
        },
    });

    assert.deepEqual(result, {
        bgm: ['assets/bgm/theme.mp3'],
        vrm: { model: [], animation: [] },
    });
    assert.deepEqual(calls, [{ command: 'get_assets_library', args: undefined }]);

    const empty = await getAssetsLibrary({ invoke: async () => null });
    assert.deepEqual(empty, {});
});

test('downloadAsset returns a character card through host staging and cleans up staged file', async () => {
    const calls = [];
    const discarded = [];
    const result = await downloadAsset(
        {
            url: 'https://raw.githubusercontent.com/SillyTavern/SillyTavern-Content/main/card.png',
            category: 'character',
            filename: 'Seraphina.png',
        },
        {
            invoke: async (command, args) => {
                calls.push({ command, args });
                return command === 'open_staged_file'
                    ? 9
                    : { path: '/cache/content/0f3a.png', name: 'card.png', kind: 'character' };
            },
            adoptStagedFile: filePath => ({ filePath, cleanup: async () => { discarded.push(filePath); } }),
            createByteStream: rid => {
                assert.equal(rid, 9);
                return new Blob([new Uint8Array([137, 80, 78, 71])]).stream();
            },
        },
    );

    assert.equal(result.type, 'image/png');
    assert.deepEqual([...new Uint8Array(result.bytes)], [137, 80, 78, 71]);
    assert.deepEqual(calls, [
        {
            command: 'stage_content_from_url',
            args: {
                url: 'https://raw.githubusercontent.com/SillyTavern/SillyTavern-Content/main/card.png',
                locale: getSillyTavernLocale(),
            },
        },
        { command: 'open_staged_file', args: { path: '/cache/content/0f3a.png' } },
    ]);
    assert.deepEqual(discarded, ['/cache/content/0f3a.png']);
});

test('downloadAsset forwards stored assets with active locale', async () => {
    const calls = [];
    const result = await downloadAsset(
        {
            url: 'https://files.catbox.moe/theme.mp3',
            category: 'bgm',
            filename: 'theme.mp3',
        },
        {
            invoke: async (command, args) => {
                calls.push({ command, args });
            },
        },
    );

    assert.deepEqual(result, { ok: true });
    assert.deepEqual(calls, [{
        command: 'download_asset',
        args: {
            url: 'https://files.catbox.moe/theme.mp3',
            category: 'bgm',
            filename: 'theme.mp3',
            locale: getSillyTavernLocale(),
        },
    }]);
});

test('deleteAsset forwards category and filename to native command', async () => {
    const calls = [];
    await deleteAsset(
        { category: 'ambient', filename: 'rain.ogg' },
        {
            invoke: async (command, args) => {
                calls.push({ command, args });
            },
        },
    );

    assert.deepEqual(calls, [{
        command: 'delete_asset',
        args: { category: 'ambient', filename: 'rain.ogg' },
    }]);
});

test('getCharacterAssets forwards name and category to native command', async () => {
    const calls = [];
    const result = await getCharacterAssets(
        { name: 'Alice', category: 'bgm' },
        {
            invoke: async (command, args) => {
                calls.push({ command, args });
                return ['/characters/Alice/bgm/theme.mp3'];
            },
        },
    );

    assert.deepEqual(result, ['/characters/Alice/bgm/theme.mp3']);
    assert.deepEqual(calls, [{
        command: 'get_character_assets',
        args: { name: 'Alice', category: 'bgm' },
    }]);

    const empty = await getCharacterAssets({ name: 'Alice', category: 'bgm' }, { invoke: async () => null });
    assert.deepEqual(empty, []);
});
