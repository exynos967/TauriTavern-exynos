import assert from 'node:assert/strict';
import test from 'node:test';

import { getChatBackups } from '../src/scripts/tauri/ipc/backups-ipc.js';
import { importCharacterChatFromForm } from '../src/scripts/tauri/ipc/chat-ops-ipc.js';

test('getChatBackups uses the metadata-only catalog only when requested', async () => {
    const invokeFn = async (command) => {
        if (command === 'list_chat_backup_catalog') {
            return [
                {
                    file_name: 'chat_alice_20260722-120000.jsonl',
                    stored_size: 1536,
                    backup_date: 1234,
                    message_count: 7,
                },
                {
                    file_name: 'chat_legacy_20260721-120000.jsonl',
                    stored_size: 512,
                    backup_date: 1000,
                },
            ];
        }
        return [{
            file_name: 'chat_legacy_20260722-120000.jsonl',
            file_size: 2048,
            message_count: 3,
            preview: 'legacy preview',
            date: 4321,
        }];
    };

    const catalogResponse = await getChatBackups({ detail: 'catalog' }, { invoke: invokeFn });
    assert.deepEqual(catalogResponse, [
        {
            file_name: 'chat_alice_20260722-120000.jsonl',
            file_size: '1.5 KB',
            backup_date: 1234,
            message_count: 7,
        },
        {
            file_name: 'chat_legacy_20260721-120000.jsonl',
            file_size: '512 B',
            backup_date: 1000,
        },
    ]);

    const legacyResponse = await getChatBackups({}, { invoke: invokeFn });
    assert.deepEqual(legacyResponse, [{
        file_name: 'chat_legacy_20260722-120000.jsonl',
        file_size: '2.0 KB',
        chat_items: 3,
        message_count: 3,
        preview_message: 'legacy preview',
        last_mes: 4321,
    }]);
});

test('importCharacterChatFromForm keeps the upload contract when a Blob also carries backup_name', async () => {
    let cleaned = false;
    const deps = {
        resolveCharacterId: async () => 'alice-id',
        materializeUploadFile: async () => ({
            filePath: '/tmp/upload.jsonl',
            cleanup: async () => {
                cleaned = true;
            },
        }),
        safeInvoke: async () => {
            return ['Uploaded Chat.jsonl'];
        },
    };

    const body = new FormData();
    body.set('backup_name', 'unrelated-extension-field');
    body.set('file_type', 'jsonl');
    body.set('avatar', new Blob(['{"chat_metadata":{}}\n']), 'upload.jsonl');

    const result = await importCharacterChatFromForm(body, deps);

    assert.deepEqual(result, { res: true, fileNames: ['Uploaded Chat.jsonl'] });
    assert.equal(cleaned, true);
});
