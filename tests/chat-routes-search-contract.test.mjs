import assert from 'node:assert/strict';
import test from 'node:test';

import {
    getRecentChats,
    renameCharacterChatFile,
    searchCharacterChats,
} from '../src/scripts/tauri/ipc/chat-ops-ipc.js';
import { ensureJsonl as kernelEnsureJsonl, stripJsonl as kernelStripJsonl } from '../src/tauri/main/kernel/chat-utils.js';

function createSearchDeps({ group = null } = {}) {
    return {
        ensureJsonl: kernelEnsureJsonl,
        stripJsonl: kernelStripJsonl,
        formatFileSize: (value) => `${value} bytes`,
        resolveCharacterId: async () => 'alice',
        safeInvoke: async (command, args) => {
            if (command === 'group_handle' && args?.request?.action === 'get') {
                return group;
            }
            if (command === 'search_chats') return [];
            const names = command === 'list_group_chat_summaries' ? args.chat_ids : ['session.jsonl'];
            return names.map(file_name => ({
                file_name,
                file_size: 1024,
                message_count: 7,
                preview: 'latest',
                date: 1770000000000,
            }));
        },
    };
}


test('searchCharacterChats returns the legacy list shape for an empty query', async () => {
    const deps = createSearchDeps();

    const results = await searchCharacterChats({ query: '   ', avatar_url: 'alice.png' }, deps);

    assert.deepEqual(results, [{
        file_name: 'session',
        file_size: '1024 bytes',
        message_count: 7,
        preview_message: 'latest',
        last_mes: 1770000000000,
    }]);
});

test('searchCharacterChats returns only matches for a non-empty query', async () => {
    const deps = createSearchDeps();

    const results = await searchCharacterChats({ query: 'dragon', avatar_url: 'alice.png' }, deps);

    assert.deepEqual(results, []);
});

test('searchCharacterChats preserves upstream-significant group chat id spaces', async () => {
    const deps = createSearchDeps({
        group: { id: 'party', chats: [' group-a ', 'group-b'] },
    });

    const results = await searchCharacterChats({ query: '', group_id: 'party' }, deps);

    assert.deepEqual(results.map(chat => chat.file_name), [' group-a ', 'group-b']);
});

test('renameCharacterChatFile returns the backend-committed character chat stem', async () => {
    const deps = {
        stripJsonl: kernelStripJsonl,
        resolveCharacterId: async () => 'alice',
        safeInvoke: async () => 'CleanName',
    };

    const result = await renameCharacterChatFile({
        avatar_url: 'alice.png',
        original_file: 'Old Name.jsonl',
        renamed_file: 'Clean/Name.jsonl',
    }, deps);

    assert.deepEqual(result, { ok: true, sanitizedFileName: 'CleanName' });
});


test('renameCharacterChatFile rejects invalid avatar_url with 400 without backend mutation', async () => {
    const deps = {
        stripJsonl: kernelStripJsonl,
        resolveCharacterId: async () => {
            throw new Error('Bad request: invalid avatar_url');
        },
        safeInvoke: async () => {
            throw new Error('safeInvoke should not be called');
        },
    };

    await assert.rejects(
        () => renameCharacterChatFile({
            avatar_url: 'thumbnail?file=alice.png',
            original_file: 'Old Name.jsonl',
            renamed_file: 'Clean Name.jsonl',
        }, deps),
        (error) => error?.status === 400 && error?.message === 'invalid avatar_url',
    );
});

test('getRecentChats orders pinned entries first and honors requested display limits', async () => {
    const deps = {
        ensureJsonl: kernelEnsureJsonl,
        stripJsonl: kernelStripJsonl,
        formatFileSize: (value) => `${value} B`,
        resolveCharacterId: async ({ avatar }) => avatar.replace(/\.png$/, ''),
        safeInvoke: async (command) => {
            if (command === 'group_handle') {
                return [{ id: 'grp-1', chats: ['g-recent'] }];
            }
            if (command === 'list_recent_chat_summaries') {
                return [
                    { character_name: 'Alice', file_name: 'pinned-old', file_size: 100, message_count: 2, preview: 'pinned', date: 100 },
                    { character_name: 'Bob', file_name: 'newest', file_size: 200, message_count: 5, preview: 'new', date: 500 },
                ];
            }
            if (command === 'list_recent_group_chat_summaries') {
                return [
                    { file_name: 'g-recent', file_size: 300, message_count: 4, preview: 'grp', date: 300 },
                ];
            }
            throw new Error(`Unexpected command: ${command}`);
        },
    };

    const recent = await getRecentChats({
        max: 1,
        pinned: [{ file_name: 'pinned-old.jsonl', avatar: 'Alice.png', group: '' }],
    }, deps);

    assert.deepEqual(recent, [
        {
            file_name: 'pinned-old.jsonl',
            file_size: '100 B',
            chat_items: 2,
            mes: 'pinned',
            last_mes: 100,
            avatar: 'Alice.png',
        },
        {
            file_name: 'newest.jsonl',
            file_size: '200 B',
            chat_items: 5,
            mes: 'new',
            last_mes: 500,
            avatar: 'Bob.png',
        },
    ]);
});
