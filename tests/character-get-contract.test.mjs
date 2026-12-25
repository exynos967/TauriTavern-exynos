import assert from 'node:assert/strict';
import test from 'node:test';

import {
    getCharacterByAvatar,
    getCharacterChats,
} from '../src/scripts/tauri/ipc/character-ipc.js';
import { ensureJsonl, stripJsonl } from '../src/tauri/main/kernel/chat-utils.js';
import { createCharacterService } from '../src/tauri/main/services/characters/character-service.js';

function storedCard(card, facts = {}) {
    return {
        json_data: JSON.stringify(card),
        avatar: 'Alice.png',
        chat: 'Alice - chat',
        create_date: '2026-10-25T12:00:00.000Z',
        chat_size: 1,
        data_size: 2,
        date_added: 3,
        date_last_chat: 4,
        ...facts,
    };
}

test('character index invalidation defers refresh until the next lookup', async () => {
    let reads = 0;
    const service = createCharacterService({
        safeInvoke: async (command) => {
            assert.equal(command, 'get_all_characters');
            reads += 1;
            return [{ name: `Character ${reads}`, avatar: `Stem ${reads}.png` }];
        },
    });

    assert.equal(await service.resolveCharacterId({ fallbackName: 'Character 1' }), 'Stem 1');
    service.invalidateCharacterCache();
    assert.equal(await service.resolveCharacterId({ fallbackName: 'Character 1' }), 'Character 1');
    assert.equal(await service.resolveCharacterId({ fallbackName: 'Character 2' }), 'Stem 2');
    assert.equal(reads, 2);
});


test('getCharacterByAvatar treats avatar_url as an exact avatar filename identity', async () => {
    const calls = [];
    const service = createCharacterService({
        safeInvoke: async (command, args) => {
            calls.push({ command, args });
            assert.equal(command, 'get_character');
            return storedCard({ spec: 'chara_card_v2', data: { name: args.name } }, { avatar: `${args.name}.png` });
        },
    });

    const cases = [
        { avatar: 'Alice#1.png', stem: 'Alice#1' },
        { avatar: 'Alice%2FB.png', stem: 'Alice%2FB' },
        { avatar: ' Alice.png', stem: ' Alice' },
        { avatar: '名字.带.点.png', stem: '名字.带.点' },
        { avatar: 'Legacy\u0080.png', stem: 'Legacy\u0080' },
    ];

    for (const item of cases) {
        const character = await getCharacterByAvatar(item.avatar, { context: service });
        assert.equal(character.avatar, `${item.stem}.png`);
    }

    assert.deepEqual(calls, cases.map((item) => ({
        command: 'get_character',
        args: { name: item.stem },
    })));
});

test('getCharacterByAvatar rejects URL-like and path-like avatar_url values before backend lookup', async () => {
    const service = createCharacterService({
        safeInvoke: async () => {
            throw new Error('safeInvoke should not be called');
        },
    });

    for (const avatarUrl of [
        'characters/Alice.png',
        '..\\Alice.png',
        'Alice.png?cache=1',
        'Alice.png#hash',
        'Alice.PNG',
        'Alice',
        'Bad\u007F.png',
    ]) {
        await assert.rejects(
            () => getCharacterByAvatar(avatarUrl, { context: service }),
            (error) => error?.status === 400 && error?.message === 'invalid avatar_url',
            avatarUrl,
        );
    }
});

test('getCharacterByAvatar rejects with 404 for exact avatar misses without falling back to character name', async () => {
    const calls = [];
    const service = createCharacterService({
        safeInvoke: async (command, args) => {
            calls.push({ command, args });
            if (command === 'get_character' && args?.name === 'Missing') {
                throw new Error('Not found: Character not found: Missing');
            }
            throw new Error(`Unexpected backend call: ${command}`);
        },
    });

    await assert.rejects(
        () => getCharacterByAvatar({ avatar_url: 'Missing.png', name: 'Alice' }, { context: service }),
        (error) => error?.status === 404 && error?.message === 'Character not found',
    );
    assert.deepEqual(calls, [
        { command: 'get_character', args: { name: 'Missing' } },
    ]);
});

test('getCharacterByAvatar keeps name lookup only when avatar identity is absent', async () => {
    const calls = [];
    const service = createCharacterService({
        safeInvoke: async (command, args) => {
            calls.push({ command, args });
            assert.equal(command, 'get_character');
            assert.deepEqual(args, { name: 'Alice' });
            return storedCard({ spec: 'chara_card_v2', data: { name: 'Alice' } });
        },
    });

    const character = await getCharacterByAvatar({ ch_name: 'Alice' }, { context: service });

    assert.equal(character.avatar, 'Alice.png');
    assert.deepEqual(calls, [
        { command: 'get_character', args: { name: 'Alice' } },
    ]);
});

test('getCharacterByAvatar returns normalized card preserving embedded v2 fields', async () => {
    const service = createCharacterService({
        safeInvoke: async () => storedCard({ spec: 'chara_card_v2', data: { name: 'Alice', description: 'd' } }),
    });
    const card = await getCharacterByAvatar('Alice.png', { context: service });
    assert.equal(card.name, 'Alice');
    assert.equal(card.avatar, 'Alice.png');
    assert.equal(card.description, 'd');
    assert.deepEqual(JSON.parse(JSON.stringify(card)), card);
});

test('getCharacterByAvatar restores open card fields without narrowing their JSON types', async () => {
    const service = createCharacterService({
        safeInvoke: async () => storedCard({
            spec: 'chara_card_v2',
            create_date: 123,
            unknown_root: { kept: true },
            data: {
                name: 'Alice',
                description: { raw: true },
                unknown_data: [1, 2, 3],
                alternate_greetings: '',
                extensions: {
                    depth_prompt: { prompt: '', depth: '', role: 'system' },
                },
            },
        }),
    });

    const character = await getCharacterByAvatar('Alice.png', { context: service });

    assert.equal(character.spec, 'chara_card_v2');
    assert.equal(character.create_date, 123);
    assert.deepEqual(character.unknown_root, { kept: true });
    assert.deepEqual(character.data.unknown_data, [1, 2, 3]);
    assert.deepEqual(character.description, { raw: true });
    assert.deepEqual(character.data.description, { raw: true });
    assert.equal(character.data.alternate_greetings, '');
    assert.equal(character.data.extensions.depth_prompt.depth, '');
});

test('getCharacterByAvatar upgrades a card without a spec and adds the facts of its file', async () => {
    const stored = storedCard({ name: 'Alice', description: 'd', creatorcomment: 'notes', tags: 'a, b', custom: 1 });
    const service = createCharacterService({ safeInvoke: async () => stored });

    const character = await getCharacterByAvatar('Alice.png', { context: service });

    assert.equal(character.spec, 'chara_card_v2');
    assert.equal(character.custom, 1);
    assert.equal(character.data.description, 'd');
    assert.equal(character.data.creator_notes, 'notes');
    assert.deepEqual(character.data.tags, ['a', 'b']);
    assert.equal(character.talkativeness, 0.5);
    for (const [field, value] of Object.entries(stored)) {
        assert.equal(character[field], value, field);
    }
});

test('getCharacterChats maps cached backend summaries to upstream listing shape', async () => {
    const calls = [];
    const safeInvoke = async (command, args) => {
        calls.push({ command, args });
        assert.equal(command, 'get_character_chats_by_id');
        assert.deepEqual(args, { dto: { name: 'Alice', simple: false } });
        return [{
            file_name: 'chat-a.jsonl',
            file_size: '20.00kb',
            chat_items: 3,
            last_message: 'cached preview',
            last_message_date: 1767225600000,
        }];
    };
    const service = createCharacterService({
        safeInvoke,
    });
    const chats = await getCharacterChats('Alice.png', {
        context: {
            ...service,
            safeInvoke,
            ensureJsonl,
            stripJsonl,
        },
    });

    assert.deepEqual(chats, [{
        file_id: 'chat-a',
        file_name: 'chat-a.jsonl',
        file_size: '20.00kb',
        chat_items: 3,
        message_count: 3,
        mes: 'cached preview',
        last_message: 'cached preview',
        preview_message: 'cached preview',
        last_mes: 1767225600000,
    }]);
    assert.equal(calls.length, 1);
});
