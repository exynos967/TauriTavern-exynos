import assert from 'node:assert/strict';
import test from 'node:test';

import { fetchChatCompletion, takeFetchRewrite } from '../src/tauri/main/services/ai/fetch-rewrite-observer.js';

test('moving a message preserves the intervening chat and key order is immaterial', async t => {
    const before = {
        messages: ['A', 'B', 'C', 'D'].map(content => ({ role: 'user', content })),
        custom_include_body: 'api_key: private123',
    };
    const after = {
        messages: ['B', 'C', 'D', 'A'].map(content => ({ content, role: 'user' })),
        model: 'private123', private123: 'value',
    };
    t.mock.method(globalThis, 'fetch', (_, init) => {
        const trace = takeFetchRewrite(init.headers, JSON.stringify(after), after);
        assert.deepEqual(trace.changedFields, ['messages', 'custom_include_body', 'model']);
        assert.equal(trace.messagesModified, 0);
        assert.equal(trace.messagesAdded, 1);
        assert.equal(trace.messagesRemoved, 1);
        assert.ok(!JSON.stringify(trace).includes('private123'));
        return Promise.resolve(new Response());
    });
    await fetchChatCompletion({ headers: {}, body: JSON.stringify(before) });
});

test('concurrent fetches use their own original body and release it on failure', async t => {
    const pending = [];
    t.mock.method(globalThis, 'fetch', (_, init) => new Promise((resolve, reject) => {
        pending.push({ headers: init.headers, resolve, reject });
    }));
    const send = model => fetchChatCompletion({ headers: {}, body: JSON.stringify({ model, api_key: 'private' }) });
    const first = send('one');
    const second = send('two');
    const changed = { model: 'private' };
    const read = index => takeFetchRewrite(pending[index].headers, JSON.stringify(changed), changed);
    const trace = read(1);
    assert.equal(trace.modelBefore, 'two');
    assert.ok(!JSON.stringify(trace).includes('private'));
    pending[1].resolve(new Response());
    await second;
    pending[0].reject(new Error('aborted'));
    await assert.rejects(first, /aborted/);
    assert.equal(read(0), undefined);
});
