import assert from 'node:assert/strict';
import test from 'node:test';

import { importCharacterFromForm } from '../src/scripts/tauri/ipc/character-ipc.js';

test('importCharacterFromForm returns character data, lorebook adoption and Agent post-import hints', async () => {
    const imported = {
        name: 'Alice',
        avatar: 'Alice.png',
        data: {
            extensions: {
                tauritavern: {
                    agentProfiles: 0,
                },
            },
        },
        extensions: {
            tauritavern: {
                skills: {
                    version: 1,
                    items: [],
                },
            },
        },
    };
    let invalidated = false;
    const deps = {
        materializeUploadFile: async () => ({ filePath: '/tmp/Alice.png', cleanup: async () => {} }),
        safeInvoke: async () => ({ character: imported, lorebook: { status: 'none' } }),
        normalizeCharacter: character => character,
        invalidateCharacterCache: () => {
            invalidated = true;
        },
    };

    const body = new FormData();
    body.set('avatar', new Blob(['png-bytes'], { type: 'image/png' }), 'Alice.png');
    body.set('file_type', 'png');

    const result = await importCharacterFromForm(body, deps);

    assert.deepEqual(result, {
        file_name: 'Alice',
        replaced: false,
        character: imported,
        lorebook: { status: 'none' },
        post_import: {
            has_agent_profiles: true,
            has_agent_skills: true,
        },
    });
    assert.equal(invalidated, true);
});

test('importCharacterFromForm uses the explicit replacement command for an existing exact avatar', async () => {
    const calls = [];
    const imported = { name: 'Updated Alice', avatar: 'Alice.png' };
    const deps = {
        materializeUploadFile: async () => ({ filePath: '/tmp/update.png', cleanup: async () => {} }),
        safeInvoke: async (command, args) => {
            calls.push({ command, args });
            return { character: imported, lorebook: { status: 'none' } };
        },
        normalizeCharacter: character => character,
        invalidateCharacterCache: () => {},
    };

    const body = new FormData();
    body.set('avatar', new Blob(['png-bytes'], { type: 'image/png' }), 'update.png');
    body.set('file_type', 'png');
    body.set('preserved_name', 'Alice.png');
    const result = await importCharacterFromForm(body, deps);

    assert.equal(result.replaced, true);
    assert.deepEqual(calls, [
        {
            command: 'replace_character',
            args: { dto: { file_path: '/tmp/update.png', name: 'Alice' } },
        },
    ]);
});

test('importCharacterFromForm replaces from a host-staged file by path and releases it on failure (#428)', async () => {
    const calls = [];
    const discarded = [];
    const deps = {
        materializeUploadFile: async () => {
            throw new Error('a staged file must not be uploaded again');
        },
        adoptStagedFile: filePath => ({ filePath, cleanup: async () => { discarded.push(filePath); } }),
        safeInvoke: async (command, args) => {
            calls.push({ command, args });
            throw new Error('Bad request: corrupt card');
        },
    };

    const body = new FormData();
    body.set('staged_path', '/cache/character-card/0f3a.png');
    body.set('file_type', 'png');
    body.set('preserved_name', 'Alice.png');
    await assert.rejects(() => importCharacterFromForm(body, deps), /corrupt card/);

    assert.deepEqual(calls, [{
        command: 'replace_character',
        args: { dto: { file_path: '/cache/character-card/0f3a.png', name: 'Alice' } },
    }]);
    assert.deepEqual(discarded, ['/cache/character-card/0f3a.png']);
});

test('importCharacterFromForm preserves an exact name when there is no character to replace', async () => {
    const calls = [];
    const imported = { name: 'Alice', avatar: 'Alice.png' };
    const deps = {
        materializeUploadFile: async () => ({ filePath: '/tmp/Alice.png', cleanup: async () => {} }),
        safeInvoke: async (command, args) => {
            calls.push({ command, args });
            if (command === 'replace_character') {
                throw new Error('Not found: Character not found: Alice');
            }
            return { character: imported, lorebook: { status: 'none' } };
        },
        normalizeCharacter: character => character,
        invalidateCharacterCache: () => {},
    };

    const body = new FormData();
    body.set('avatar', new Blob(['png-bytes'], { type: 'image/png' }), 'Alice.png');
    body.set('file_type', 'png');
    body.set('preserved_name', 'Alice.png');
    const result = await importCharacterFromForm(body, deps);

    assert.equal(result.replaced, false);
    assert.deepEqual(calls, [
        {
            command: 'replace_character',
            args: { dto: { file_path: '/tmp/Alice.png', name: 'Alice' } },
        },
        {
            command: 'import_character',
            args: {
                dto: {
                    file_path: '/tmp/Alice.png',
                    preserve_file_name: 'Alice.png',
                },
            },
        },
    ]);
});

test('importCharacterFromForm rejects non-exact preserved avatar identities before staging', async () => {
    const deps = {
        materializeUploadFile: async () => {
            throw new Error('invalid identity must be rejected before staging');
        },
    };

    for (const preservedName of ['Alice.PNG', 'Alice.png ', 'folder/Alice.png', 'Alice.png?cache=1']) {
        const body = new FormData();
        body.set('avatar', new Blob(['png-bytes'], { type: 'image/png' }), 'update.png');
        body.set('file_type', 'png');
        body.set('preserved_name', preservedName);
        await assert.rejects(
            () => importCharacterFromForm(body, deps),
            (error) => error?.status === 400,
            preservedName,
        );
    }
});
