import assert from 'node:assert/strict';
import test from 'node:test';

import { getSillyTavernLocale } from '../src/tauri/main/adapters/st/sillytavern-i18n.js';
import { deleteSecret, rotateSecret, writeSecret } from '../src/scripts/tauri/ipc/settings-ipc.js';
import { callVectorAction, listEmbeddingModels } from '../src/scripts/tauri/ipc/vector-ipc.js';

const SECRET_BACKED_METADATA = [
    'get_openrouter_credits',
    'get_nanogpt_credits',
];

test('provider credential mutations invalidate only secret-backed metadata', async () => {
    const invalidations = [];
    const secretStateInvalidations = [];
    const deps = {
        invoke: async () => 'secret-id',
        invalidate: (command, args) => secretStateInvalidations.push({ command, args }),
        invalidateAll: command => invalidations.push(command),
    };

    for (const run of [
        () => writeSecret({ key: 'api_key_openrouter', value: 'new-key' }, deps),
        () => deleteSecret({ key: 'api_key_nanogpt', id: 'secret-id' }, deps),
        () => rotateSecret({ key: 'api_key_openrouter', id: 'secret-id' }, deps),
    ]) {
        invalidations.length = 0;
        secretStateInvalidations.length = 0;
        await run();
        assert.deepEqual(invalidations, SECRET_BACKED_METADATA);
        assert.deepEqual(secretStateInvalidations, [
            { command: 'secret_handle', args: { request: { action: 'read_state' } } },
        ]);
    }

    invalidations.length = 0;
    secretStateInvalidations.length = 0;
    await writeSecret({ key: 'api_key_openai', value: 'new-key' }, deps);
    assert.deepEqual(invalidations, []);
    assert.deepEqual(secretStateInvalidations, [
        { command: 'secret_handle', args: { request: { action: 'read_state' } } },
    ]);
});

test('vector IPC helpers preserve success and validation errors', async () => {
    const calls = [];
    const invokeFn = async (command, payload) => {
        calls.push({ command, payload });
        if (payload.path === 'query') {
            throw new Error('Bad request: searchText is required');
        }
        if (payload.path === 'models') {
            return { status: 200, kind: 'json', body: [{ id: '@cf/baai/bge-m3' }] };
        }
        return { status: 200, kind: 'empty', body: null };
    };

    const inserted = await callVectorAction('insert', { collectionId: 'chat-1', items: [], source: 'transformers' }, invokeFn);
    assert.equal(inserted, undefined);
    assert.deepEqual(calls[0], {
        command: 'vector_handle',
        payload: {
            path: 'insert',
            request: { collectionId: 'chat-1', items: [], source: 'transformers' },
            locale: getSillyTavernLocale(),
        },
    });

    const models = await listEmbeddingModels('workers_ai', { workers_ai_account_id: 'account-id' }, invokeFn);
    assert.deepEqual(models, [{ id: '@cf/baai/bge-m3' }]);
    assert.deepEqual(calls[1].payload.request, { workers_ai_account_id: 'account-id', source: 'workers_ai' });
    assert.equal(calls[1].payload.path, 'models');

    await assert.rejects(
        () => callVectorAction('query', { collectionId: 'chat-1' }, invokeFn),
        (err) => err?.status === 400 && err?.message === 'Bad request: searchText is required',
    );

    await assert.rejects(
        () => callVectorAction('not-yet-known', {}, invokeFn),
        (err) => err?.status === 404 && err?.message === 'Unsupported vector endpoint: not-yet-known',
    );
});

test('vector IPC classifies operation-wide recoverable failures', async () => {
    for (const [message, status, cause] of [
        ['Unauthorized: bad key', 401, 'embedding_auth_failed'],
        ['Conflict: stale dimensions', 409, 'vector_index_conflict'],
        ['Too many requests: retry later', 429, 'embedding_rate_limited'],
        ['Internal server error: provider offline', 500, 'embedding_unavailable'],
    ]) {
        await assert.rejects(
            () => callVectorAction('insert', {}, async () => {
                throw new Error(message);
            }),
            (err) => err?.status === status && err?.cause === cause,
        );
    }
});
