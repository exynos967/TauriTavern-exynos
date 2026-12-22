import assert from 'node:assert/strict';
import test from 'node:test';

import {
    CHARACTER_CREATE_WARNINGS,
    createCharacter,
    deleteCharacterByAvatar,
    duplicateCharacterByAvatar,
    editCharacterAvatar,
    mergeCharacterAttributes,
} from '../src/scripts/tauri/ipc/character-ipc.js';
import { createCharacterCreateService } from '../src/tauri/main/services/characters/character-create-service.js';
import { buildCharacterCard, payloadToCreateCharacterDto } from '../src/tauri/main/services/characters/character-create-mapper.js';
import { createCharacterFormService } from '../src/tauri/main/services/characters/character-form-service.js';

test('editCharacterAvatar delegates multipart avatar replacement only', async () => {
    const calls = [];
    let invalidated = false;
    const deps = {
        editCharacterAvatarFromForm: async (formData, url) => {
            calls.push({ formData, url });
        },
        invalidateCharacterCache: () => {
            invalidated = true;
        },
    };

    const body = new FormData();
    body.set('avatar_url', 'Alice.png');
    body.set('avatar', new Blob(['avatar-bytes'], { type: 'image/png' }), 'avatar.png');
    const url = new URL('http://localhost/api/characters/edit-avatar?crop=%7B%7D');

    const result = await editCharacterAvatar(body, { ...deps, requestUrl: url });

    assert.deepEqual(result, { ok: true });
    assert.equal(calls.length, 1);
    assert.equal(calls[0].formData, body);
    assert.equal(calls[0].url, url);
    assert.equal(invalidated, true);
});


test('editCharacterAvatar rejects non-multipart payloads', async () => {
    const deps = {
        editCharacterAvatarFromForm: async () => {
            throw new Error('should not be called');
        },
    };

    await assert.rejects(
        () => editCharacterAvatar({ avatar_url: 'Alice.png' }, deps),
        (error) => error?.status === 400 && error?.message === 'Expected multipart form data',
    );
});

test('character form edit preserves the embedded lorebook while updating ordinary fields', async () => {
    const calls = [];
    const service = createCharacterFormService({
        safeInvoke: async (command, args) => calls.push({ command, args }),
        resolveCharacterId: async () => 'Alice',
        resolveExistingCharacterId: async () => 'Alice',
        materializeUploadFile: async () => {
            throw new Error('materializeUploadFile should not be called');
        },
    });
    const characterBook = {
        name: 'Embedded Lore',
        entries: [{ keys: ['alpha'], content: 'kept' }],
    };
    const body = new FormData();
    body.set('avatar_url', 'Alice.png');
    body.set('ch_name', 'Alice');
    body.set('world', 'Local Lore');
    body.set('description', 'updated');
    body.set('json_data', JSON.stringify({
        data: {
            character_book: characterBook,
            extensions: { world: 'Local Lore' },
        },
    }));

    await service.editCharacterFromForm(body, new URL('http://localhost/api/characters/edit'));

    assert.equal(calls.length, 1);
    const written = JSON.parse(calls[0].args.dto.card_json);
    assert.deepEqual(written.data.character_book, characterBook);
    assert.equal(written.data.description, 'updated');
    assert.equal(calls[0].args.dto.materialize_primary_lorebook, true);
});

test('character form edit keeps blank alternate greetings', async () => {
    const calls = [];
    const service = createCharacterFormService({
        safeInvoke: async (command, args) => calls.push({ command, args }),
        resolveCharacterId: async () => 'Alice',
        resolveExistingCharacterId: async () => 'Alice',
        materializeUploadFile: async () => {
            throw new Error('materializeUploadFile should not be called');
        },
    });
    const body = new FormData();
    body.set('avatar_url', 'Alice.png');
    body.set('ch_name', 'Alice');
    for (const greeting of ['Hi', '', ' ']) {
        body.append('alternate_greetings', greeting);
    }

    await service.editCharacterFromForm(body, new URL('http://localhost/api/characters/edit'));

    const written = JSON.parse(calls[0].args.dto.card_json);
    assert.deepEqual(written.data.alternate_greetings, ['Hi', '', ' ']);
    assert.deepEqual(
        buildCharacterCard({ ch_name: 'Alice', alternate_greetings: '' }).data.alternate_greetings,
        [],
    );
    assert.deepEqual(
        buildCharacterCard({
            ch_name: 'Alice',
            alternate_greetings: ['Hi', '', null, undefined, { ignored: true }, 7],
        }).data.alternate_greetings,
        ['Hi', '', '7'],
    );
});

test('character form ignores malformed optional card JSON and saves owned fields', async () => {
    const calls = [];
    const service = createCharacterFormService({
        safeInvoke: async (command, args) => calls.push({ command, args }),
        resolveCharacterId: async () => 'Alice',
        resolveExistingCharacterId: async () => 'Alice',
        materializeUploadFile: async () => {
            throw new Error('materializeUploadFile should not be called');
        },
    });
    const body = new FormData();
    body.set('avatar_url', 'Alice.png');
    body.set('ch_name', 'Alice');
    body.set('description', 'recovered');
    body.set('json_data', '{');
    body.set('extensions', '[');

    await service.editCharacterFromForm(body, new URL('http://localhost/api/characters/edit'));

    assert.equal(calls.length, 1);
    const written = JSON.parse(calls[0].args.dto.card_json);
    assert.equal(written.data.description, 'recovered');
    assert.equal(written.spec, 'chara_card_v2');
});

test('createCharacter accepts upstream JSON character payloads', async () => {
    const calls = [];
    const deps = {
        createCharacterFromForm: async () => {
            throw new Error('createCharacterFromForm should not be called');
        },
        createCharacterFromPayload: async (payload) => {
            calls.push({ type: 'payload', payload });
            return { character: { avatar: 'Alice.png' }, warnings: [] };
        },
        invalidateCharacterCache: () => calls.push({ type: 'invalidate' }),
    };

    const payload = {
        ch_name: 'Alice',
        description: 'A friendly assistant',
        first_mes: 'Hello',
        world: 'Shared Lore',
        extensions: '{}',
    };

    const result = await createCharacter(payload, deps);

    assert.deepEqual(result, {
        avatar: 'Alice.png',
        character: { avatar: 'Alice.png' },
        warnings: [],
    });
    assert.deepEqual(calls, [
        { type: 'payload', payload },
        { type: 'invalidate' },
    ]);
});

test('createCharacter returns avatar and exposes avatar fallback warnings', async () => {
    const calls = [];
    const warning = {
        code: CHARACTER_CREATE_WARNINGS.AVATAR_IMPORT_FAILED,
        message: 'Failed to stage upload: simulated failure',
    };
    const deps = {
        createCharacterFromForm: async (formData, url) => {
            calls.push({ type: 'form', formData, url });
            return {
                character: { avatar: 'Alice.png' },
                warnings: [warning],
            };
        },
        createCharacterFromPayload: async () => {
            throw new Error('createCharacterFromPayload should not be called');
        },
        invalidateCharacterCache: () => calls.push({ type: 'invalidate' }),
    };

    const body = new FormData();
    body.set('ch_name', 'Alice');
    body.set('avatar', new Blob(['avatar-bytes'], { type: 'image/png' }), 'avatar.png');
    const url = new URL('http://localhost/api/characters/create');

    const result = await createCharacter(body, { ...deps, requestUrl: url });

    assert.equal(result.avatar, 'Alice.png');
    assert.deepEqual(result.warnings, [warning]);
    assert.deepEqual(calls, [
        { type: 'form', formData: body, url },
        { type: 'invalidate' },
    ]);
});

test('duplicateCharacterByAvatar rejects path-like avatar_url before resolving characters', async () => {
    const deps = {
        resolveExistingCharacterId: async () => {
            throw new Error('resolveExistingCharacterId should not be called');
        },
        safeInvoke: async () => {
            throw new Error('safeInvoke should not be called');
        },
        normalizeCharacter: (character) => character,
        getAllCharacters: async () => [],
    };

    await assert.rejects(
        () => duplicateCharacterByAvatar({ avatar_url: '../Alice.png' }, deps),
        (error) => error?.status === 400 && error?.message === 'invalid avatar_url',
    );
});


test('deleteCharacterByAvatar rejects URL-like avatar_url with 400 without backend mutation', async () => {
    const deps = {
        resolveCharacterId: async () => {
            throw new Error('Bad request: invalid avatar_url');
        },
        safeInvoke: async () => {
            throw new Error('safeInvoke should not be called');
        },
        getAllCharacters: async () => [],
    };

    await assert.rejects(
        () => deleteCharacterByAvatar({ avatar_url: 'Alice.png#hash', name: 'Alice' }, deps),
        (error) => error?.status === 400 && error?.message === 'invalid avatar_url',
    );
});




test('mergeCharacterAttributes rejects invalid bulk avatar filenames before backend work', async () => {
    const deps = {
        safeInvoke: async () => {
            throw new Error('safeInvoke should not be called');
        },
        getAllCharacters: async () => [],
    };

    await assert.rejects(
        () => mergeCharacterAttributes({
            avatars: ['Alice.png', 'Alice.png?cache=1'],
            data: { data: { description: 'Updated' } },
        }, deps),
        (error) => error?.status === 400 && error?.message === 'invalid avatars[1]',
    );
});






test('character create mapper only materializes flat world payloads', () => {
    const dto = payloadToCreateCharacterDto({
        ch_name: 'Alice',
        extensions: JSON.stringify({ world: 'extension-book' }),
    });

    assert.equal(dto.primary_lorebook, null);
    assert.equal(JSON.parse(dto.card_json).data.extensions.world, 'extension-book');
});




test('character create service uses default avatar when upload materialization fails', async () => {
    const invokes = [];
    const originalWarn = console.warn;
    const warnings = [];
    console.warn = (...args) => warnings.push(args);

    try {
        const service = createCharacterCreateService({
            safeInvoke: async (command, args) => {
                invokes.push({ command, args });
                if (command !== 'create_character') {
                    throw new Error(`unexpected command: ${command}`);
                }
                return { avatar: 'Assistant.png' };
            },
            materializeUploadFile: async (file, options) => {
                assert.ok(file instanceof Blob);
                assert.deepEqual(options, { kind: 'avatar', preferredName: 'assistant.png' });
                throw new Error('Failed to stage upload: simulated temp write failure');
            },
        });

        const formData = new FormData();
        formData.set('file_name', 'Assistant');
        formData.set('ch_name', 'Neutral Assistant');
        formData.set('avatar', new Blob(['avatar-bytes'], { type: 'image/png' }), 'assistant.png');

        const outcome = await service.createCharacterFromForm(
            formData,
            new URL('http://localhost/api/characters/create'),
        );

        assert.deepEqual(outcome, {
            character: { avatar: 'Assistant.png' },
            warnings: [{
                code: CHARACTER_CREATE_WARNINGS.AVATAR_IMPORT_FAILED,
                message: 'Failed to stage upload: simulated temp write failure',
            }],
        });
        assert.deepEqual(invokes, [
            {
                command: 'create_character',
                args: {
                    dto: {
                        card_json: JSON.stringify({
                            name: 'Neutral Assistant',
                            description: '',
                            personality: '',
                            scenario: '',
                            first_mes: '',
                            mes_example: '',
                            creatorcomment: '',
                            avatar: 'none',
                            talkativeness: 0.5,
                            fav: false,
                            tags: [],
                            spec: 'chara_card_v2',
                            spec_version: '2.0',
                            data: {
                                name: 'Neutral Assistant',
                                description: '',
                                personality: '',
                                scenario: '',
                                first_mes: '',
                                mes_example: '',
                                creator_notes: '',
                                system_prompt: '',
                                post_history_instructions: '',
                                tags: [],
                                creator: '',
                                character_version: '',
                                alternate_greetings: [],
                                extensions: {
                                    talkativeness: 0.5,
                                    fav: false,
                                    world: '',
                                    depth_prompt: {
                                        prompt: '',
                                        depth: 4,
                                        role: 'system',
                                    },
                                },
                            },
                        }),
                        file_name: 'Assistant',
                        primary_lorebook: null,
                    },
                },
            },
        ]);
        assert.equal(warnings.length, 1);
    } finally {
        console.warn = originalWarn;
    }
});
