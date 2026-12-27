import assert from 'node:assert/strict';
import test from 'node:test';

import { installHostIdentity } from './helpers/host-identity.mjs';
import { createByteCommitHandlers } from './helpers/ipc-commit-stub.mjs';
import { createRouteRegistry } from '../src/tauri/main/router.js';
import { jsonResponse } from '../src/tauri/main/http-utils.js';
import { stripJsonl } from '../src/tauri/main/kernel/chat-utils.js';
import { registerWorldInfoRoutes } from '../src/tauri/main/routes/worldinfo-routes.js';
import { registerChatRoutes } from '../src/tauri/main/routes/chat-routes.js';
import { registerCorsProxyRoutes } from '../src/tauri/main/routes/cors-proxy-routes.js';
import {
    acceptActiveChatRevision,
    attachPayloadRevision,
    captureActiveChatRevisionSession,
    clearActiveChatRevision,
    getActiveChatRevision,
    isActiveChatRevisionSession,
    updateChatMetadataDirect,
} from '../src/scripts/tauri/chat/commit.js';
import {
    clearTrackedWorldInfoRevision,
    getTrackedWorldInfoRevision,
} from '../src/scripts/tauri/world-info/revision.js';

const ORIGIN = 'http://tauri.localhost';

function createWorldInfoHarness(t, { onFinish, onDelete } = {}) {
    t.after(installHostIdentity());
    const commits = [];
    const calls = [];
    const invalidated = [];
    const wiHandlers = createByteCommitHandlers('world_info', (session) => {
        commits.push(session);
        return onFinish ? onFinish(session) : { revision: 11 };
    });

    const invoke = async (command, args, options) => {
        calls.push({ command, args, options });
        if (command in wiHandlers) {
            return wiHandlers[command](args, options);
        }
        if (command === 'delete_world_info') {
            return onDelete ? onDelete(args) : null;
        }
        throw new Error(`Unexpected command: ${command}`);
    };

    const router = createRouteRegistry();
    registerWorldInfoRoutes(router, {
        safeInvoke: invoke,
        invokeTransport: invoke,
        invalidateInvokeAll: (key) => invalidated.push(key),
    }, { jsonResponse });

    const post = (path, body, headers = {}) => {
        const url = new URL(path, ORIGIN);
        return router.handle({
            url,
            path: url.pathname,
            method: 'POST',
            input: url.href,
            init: { method: 'POST', body, headers },
        });
    };

    return { calls, commits, invalidated, post };
}

function createChatHarness(t, invokeImpl, overrides = {}) {
    t.after(installHostIdentity());
    t.after(() => clearActiveChatRevision());

    const calls = [];
    const invoke = async (command, args, options) => {
        calls.push({ command, args, options });
        return invokeImpl(command, args, options);
    };

    const previousWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
    globalThis.window = {
        location: new URL(`${ORIGIN}/`),
        __TAURI_INTERNALS__: { invoke },
        __TAURITAVERN__: { invoke: { safeInvoke: invoke, invalidateAll() {} } },
    };
    t.after(() => {
        if (previousWindow) {
            Object.defineProperty(globalThis, 'window', previousWindow);
        } else {
            delete globalThis.window;
        }
    });

    const router = createRouteRegistry();
    registerChatRoutes(router, {
        safeInvoke: invoke,
        invokeTransport: invoke,
        stripJsonl,
        resolveCharacterId: async ({ avatar, fallbackName } = {}) => {
            if (typeof avatar === 'string' && avatar) return avatar.replace(/\.png$/i, '');
            return fallbackName || 'Alice';
        },
        ...overrides,
    }, { jsonResponse });

    const post = (path, body, headers = {}) => {
        const url = new URL(path, ORIGIN);
        return router.handle({
            url,
            path: url.pathname,
            method: 'POST',
            input: url.href,
            init: { method: 'POST', body: JSON.stringify(body), headers: { 'Content-Type': 'application/json', ...headers } },
        });
    };

    return { calls, post };
}

function createCorsProxyHarness(t, reply) {
    t.after(installHostIdentity());
    const calls = [];
    const router = createRouteRegistry();
    registerCorsProxyRoutes(router, {
        invokeTransport: async (command, args, options) => {
            calls.push({ command, args, options });
            return await reply(command, args, options);
        },
    });
    const fetch = (input, init = {}) => {
        const rawUrl = input instanceof Request ? input.url : input;
        const url = new URL(rawUrl, ORIGIN);
        const method = init.method ?? (input instanceof Request ? input.method : 'GET');
        return router.handle({ url, path: url.pathname, method, input, init });
    };
    return { calls, fetch };
}

test('worldinfo-routes: force overrides expectedRevision from body and headers on edit and delete', async (t) => {
    const bookName = 'Force Override Book';
    t.after(() => clearTrackedWorldInfoRevision(bookName));

    const { calls, commits, post } = createWorldInfoHarness(t);

    // 1. Body `force: true` overrides both body `expectedRevision` (even invalid) and header revision.
    const res1 = await post(
        '/api/worldinfo/edit',
        JSON.stringify({ name: bookName, expectedRevision: 'invalid', force: true, entries: {} }),
        { 'x-world-info-expected-revision': '99' },
    );
    assert.equal(res1.status, 200);
    assert.deepEqual(await res1.json(), { ok: true, revision: 11 });
    assert.equal('expectedRevision' in commits[0].metadata, false);

    // 2. Header `x-world-info-force: true` and `x-force: 1` override expectedRevision on edit.
    const res2 = await post(
        '/api/worldinfo/edit',
        JSON.stringify({ name: bookName, expected_revision: 5, entries: {} }),
        { 'x-world-info-force': 'true' },
    );
    assert.equal(res2.status, 200);
    assert.equal('expectedRevision' in commits[1].metadata, false);

    const res3 = await post(
        '/api/worldinfo/edit',
        JSON.stringify({ name: bookName, entries: {} }),
        { 'x-expected-revision': '7', 'x-force': '1' },
    );
    assert.equal(res3.status, 200);
    assert.equal('expectedRevision' in commits[2].metadata, false);

    // 3. Explicit body `force: false` takes precedence over header `x-world-info-force: true` and enforces expectedRevision.
    const res4 = await post(
        '/api/worldinfo/edit',
        JSON.stringify({ name: bookName, force: false, expectedRevision: 4, entries: {} }),
        { 'x-world-info-force': 'true' },
    );
    assert.equal(res4.status, 200);
    assert.equal(commits[3].metadata.expectedRevision, 4);

    // 4. Delete route: force overrides expectedRevision from body or header.
    const deleteRes = await post(
        '/api/worldinfo/delete',
        JSON.stringify({ name: bookName, expected_revision: 8, force: 'true' }),
        { 'x-world-info-expected-revision': '8' },
    );
    assert.equal(deleteRes.status, 200);
    const deleteCall = calls.findLast((call) => call.command === 'delete_world_info');
    assert.deepEqual(deleteCall.args, { dto: { name: bookName } });
});

test('worldinfo-routes: invalid expectedRevision values from body and headers return 400 without invoking backend', async (t) => {
    const { calls, post } = createWorldInfoHarness(t);

    const invalidCases = [
        { label: 'body negative number', path: '/api/worldinfo/edit', body: JSON.stringify({ name: 'B', expectedRevision: -1 }) },
        { label: 'body float number', path: '/api/worldinfo/edit', body: JSON.stringify({ name: 'B', expectedRevision: 1.5 }) },
        { label: 'body non-numeric string', path: '/api/worldinfo/edit', body: JSON.stringify({ name: 'B', expected_revision: 'abc' }) },
        { label: 'body scientific notation string', path: '/api/worldinfo/edit', body: JSON.stringify({ name: 'B', expectedRevision: '1e3' }) },
        { label: 'body non-safe integer', path: '/api/worldinfo/edit', body: JSON.stringify({ name: 'B', expectedRevision: Number.MAX_SAFE_INTEGER + 1 }) },
        { label: 'body non-safe integer string', path: '/api/worldinfo/edit', body: JSON.stringify({ name: 'B', expected_revision: '9007199254740992' }) },
        { label: 'body boolean revision', path: '/api/worldinfo/edit', body: JSON.stringify({ name: 'B', expectedRevision: true }) },
        { label: 'body object revision', path: '/api/worldinfo/edit', body: JSON.stringify({ name: 'B', expectedRevision: {} }) },
        { label: 'object body NaN revision', path: '/api/worldinfo/edit', body: { name: 'B', expectedRevision: Number.NaN } },
        { label: 'header x-world-info-expected-revision negative', path: '/api/worldinfo/edit', body: JSON.stringify({ name: 'B' }), headers: { 'x-world-info-expected-revision': '-3' } },
        { label: 'header x-expected-revision float', path: '/api/worldinfo/edit', body: JSON.stringify({ name: 'B' }), headers: { 'x-expected-revision': '2.25' } },
        { label: 'header x-expected-revision non-numeric', path: '/api/worldinfo/edit', body: JSON.stringify({ name: 'B' }), headers: { 'x-expected-revision': 'four' } },
        { label: 'header x-world-info-expected-revision non-safe int', path: '/api/worldinfo/edit', body: JSON.stringify({ name: 'B' }), headers: { 'x-world-info-expected-revision': '9007199254740992' } },
        { label: 'delete body negative', path: '/api/worldinfo/delete', body: JSON.stringify({ name: 'B', expectedRevision: -1 }) },
        { label: 'delete body float', path: '/api/worldinfo/delete', body: JSON.stringify({ name: 'B', expected_revision: 3.14 }) },
        { label: 'delete header non-numeric', path: '/api/worldinfo/delete', body: JSON.stringify({ name: 'B' }), headers: { 'x-expected-revision': 'nan' } },
        { label: 'delete header non-safe int', path: '/api/worldinfo/delete', body: JSON.stringify({ name: 'B' }), headers: { 'x-world-info-expected-revision': '9007199254740992' } },
    ];

    for (const item of invalidCases) {
        const res = await post(item.path, item.body, item.headers);
        assert.equal(res.status, 400, item.label);
        const json = await res.json();
        assert.match(json.error, /expectedRevision/i, item.label);
    }

    assert.equal(calls.length, 0, 'invalid revisions must never reach backend IPC');

    // Sanity check: revision 0 (number or trimmed numeric string) is accepted.
    const validZero = await post('/api/worldinfo/delete', JSON.stringify({ name: 'ZeroBook' }), {
        'x-expected-revision': ' 0 ',
    });
    assert.equal(validZero.status, 200);
    assert.deepEqual(calls, [{ command: 'delete_world_info', args: { dto: { name: 'ZeroBook', expectedRevision: 0 } }, options: undefined }]);
});

test('worldinfo-routes: string edit body passes through byte-for-byte verbatim while extracting concurrency metadata', async (t) => {
    const bookName = 'Verbatim Book';
    t.after(() => clearTrackedWorldInfoRevision(bookName));

    const { commits, post } = createWorldInfoHarness(t, {
        onFinish: () => ({ revision: 12 }),
    });

    const rawJson = '{\n  "entries":   {\n    "0": { "comment": "keep   spacing", "order": 1 }\n  },\n  "expected_revision":   7,\n  "name": "Verbatim Book"\n}\n';
    const res = await post('/api/worldinfo/edit', rawJson, { 'Content-Type': 'application/json' });

    assert.equal(res.status, 200);
    assert.deepEqual(await res.json(), { ok: true, revision: 12 });
    assert.equal(commits.length, 1);
    assert.equal(commits[0].metadata.expectedRevision, 7);
    assert.equal(commits[0].text, rawJson);
    assert.equal(getTrackedWorldInfoRevision(bookName), 12);
});

test('chat-routes: maps integrity errors to 400 and optimistic-lock conflicts to 409 for character and group saves', async (t) => {
    const chatPayload = [{ chat_metadata: {} }, { name: 'Alice', mes: 'hi' }];

    for (const { label, path, body } of [
        {
            label: 'character chat',
            path: '/api/chats/save',
            body: { avatar_url: 'Alice.png', file_name: 'session.jsonl', chat: chatPayload, expected_revision: 3 },
        },
        {
            label: 'group chat',
            path: '/api/chats/group/save',
            body: { id: 'grp-chat.jsonl', chat: chatPayload, expected_revision: 3 },
        },
    ]) {
        // 1. Integrity validation failure -> 400 { error: 'integrity' }.
        {
            const handlers = createByteCommitHandlers('chat', () => {
                throw { BadRequest: 'integrity' };
            });
            const { post } = createChatHarness(t, (command, args, options) => handlers[command](args, options));
            const res = await post(path, body);
            assert.equal(res.status, 400, `${label} integrity status`);
            assert.deepEqual(await res.json(), { error: 'integrity' }, `${label} integrity body`);
        }

        // 2. Optimistic-lock conflict -> 409 { error: 'conflict', details }.
        {
            const handlers = createByteCommitHandlers('chat', () => {
                throw { Conflict: 'chat revision mismatch: expected 3, actual 5' };
            });
            const { post } = createChatHarness(t, (command, args, options) => handlers[command](args, options));
            const res = await post(path, body);
            assert.equal(res.status, 409, `${label} conflict status`);
            assert.deepEqual(
                await res.json(),
                { error: 'conflict', details: 'Conflict: chat revision mismatch: expected 3, actual 5' },
                `${label} conflict body`,
            );
        }
    }
});

test('chat-routes: out-of-order plugin acknowledgements cannot rewind the next editor save', async (t) => {
    const target = { kind: 'character', characterId: 'Alice', fileName: 'session' };
    const chat = [{ chat_metadata: {} }];
    const entered = Promise.withResolvers();
    const release = Promise.withResolvers();
    let revision = 1;
    const handlers = createByteCommitHandlers('chat', async () => {
        const saved = ++revision;
        if (saved === 2) {
            entered.resolve();
            await release.promise;
        }
        return { revision: saved };
    });
    const { post } = createChatHarness(t, (command, args, options) => {
        if (command === 'update_chat_metadata') {
            if (args.expectedRevision !== revision) throw { Conflict: 'Chat revision conflict' };
            return { revision: ++revision };
        }
        return handlers[command](args, options);
    });
    attachPayloadRevision(chat, target, revision);
    acceptActiveChatRevision(target, chat);
    const save = () => post('/api/chats/save', { avatar_url: 'Alice.png', file_name: 'session.jsonl', chat });
    const first = save();
    await entered.promise;
    assert.equal((await save()).status, 200);
    release.resolve();
    assert.equal((await first).status, 200);
    await updateChatMetadataDirect({ target, chatMetadata: {} });
    assert.equal(getActiveChatRevision(target), 4);
});

test('chat-routes: a late plugin save cannot authorize overwriting a reopened chat', async (t) => {
    const target = { kind: 'group', chatId: 'party' };
    const entered = Promise.withResolvers();
    const release = Promise.withResolvers();
    const handlers = createByteCommitHandlers('chat', () => {
        entered.resolve();
        return release.promise;
    });
    const { post } = createChatHarness(t, (command, args, options) => handlers[command](args, options));
    const open = () => {
        const payload = [{ chat_metadata: {} }];
        attachPayloadRevision(payload, target, 3);
        acceptActiveChatRevision(target, payload);
    };
    open();
    const saving = post('/api/chats/group/save', { id: 'party', chat: [{ chat_metadata: {} }] });
    await entered.promise;
    open();
    release.resolve({ revision: 4 });
    assert.equal((await saving).status, 200);
    assert.equal(getActiveChatRevision(target), 3);
});

test('chat-routes: group chat rename rebinds/clears old revision binding and group delete clears active revision binding', async (t) => {
    const { post } = createChatHarness(t, async (command, args) => {
        if (command === 'rename_group_chat') {
            assert.deepEqual(args, {
                dto: { old_file_name: 'party-old', new_file_name: 'party/new' },
            });
            return 'party_new_sanitized';
        }
        if (command === 'delete_group_chat') {
            return null;
        }
        throw new Error(`Unexpected command: ${command}`);
    });

    const oldTarget = { kind: 'group', chatId: 'party-old' };
    const newTarget = { kind: 'group', chatId: 'party_new_sanitized' };
    const payload = [{ chat_metadata: {} }];
    attachPayloadRevision(payload, oldTarget, 9);
    acceptActiveChatRevision(oldTarget, payload);
    const oldSession = captureActiveChatRevisionSession(oldTarget);
    assert.equal(getActiveChatRevision(oldTarget), 9);
    assert.equal(isActiveChatRevisionSession(oldSession), true);

    // 1. Group chat rename clears old target binding, invalidates pre-rename session handle, and rebinds to sanitized target.
    const renameRes = await post('/api/chats/group/rename', {
        original_file: 'party-old.jsonl',
        renamed_file: 'party/new.jsonl',
    });
    assert.equal(renameRes.status, 200);
    assert.deepEqual(await renameRes.json(), { ok: true, sanitizedFileName: 'party_new_sanitized' });
    assert.equal(getActiveChatRevision(oldTarget), undefined);
    assert.equal(isActiveChatRevisionSession(oldSession), false);
    assert.equal(getActiveChatRevision(newTarget), 9);

    // 2. Deleting a different group chat leaves the active group revision untouched.
    const deleteOtherRes = await post('/api/chats/group/delete', { id: 'unrelated-group.jsonl' });
    assert.equal(deleteOtherRes.status, 200);
    assert.equal(getActiveChatRevision(newTarget), 9);

    // 3. Deleting the active group chat clears its revision binding.
    const deleteActiveRes = await post('/api/chats/group/delete', { id: 'party_new_sanitized.jsonl' });
    assert.equal(deleteActiveRes.status, 200);
    assert.equal(getActiveChatRevision(newTarget), undefined);
});

test('cors-proxy-routes: invalid percent-encoding returns 400 without invoking backend', async (t) => {
    const { calls, fetch } = createCorsProxyHarness(t, () => {
        throw new Error('invokeTransport must not be called for malformed proxy URLs');
    });

    for (const badPath of [
        '/proxy/https%3A%2F%2Fapi.example.com%2F%ZZ',
        '/proxy/https%3A%2F%2Fapi.example.com%2Ftrailing%',
    ]) {
        const res = await fetch(badPath, { method: 'GET' });
        assert.equal(res.status, 400, badPath);
        assert.match(await res.text(), /Bad request: invalid proxy target/i, badPath);
    }

    assert.equal(calls.length, 0);
});

test('cors-proxy-routes: in-flight abort, mid-stream abort, and response body cancel close the backend resource rid strictly once', async (t) => {
    // 1. In-flight abort cancels the request and closes a late-resolving rid strictly once via deferred promise gate.
    {
        const invokeStarted = Promise.withResolvers();
        let release;
        const gate = new Promise((resolve) => {
            release = resolve;
        });
        const closeDone = Promise.withResolvers();
        const { calls, fetch } = createCorsProxyHarness(t, (command) => {
            if (command === 'send_cors_proxy_request') {
                invokeStarted.resolve();
                return gate;
            }
            if (command === 'cancel_cors_proxy_request') return true;
            if (command === 'plugin:resources|close') {
                closeDone.resolve();
                return null;
            }
            throw new Error(`Unexpected command: ${command}`);
        });

        const controller = new AbortController();
        const pending = fetch('/proxy/https://api.example.com/in-flight-abort', {
            method: 'GET',
            signal: controller.signal,
        });

        await invokeStarted.promise;
        const sendCall = calls.find((call) => call.command === 'send_cors_proxy_request');
        const sentMeta = JSON.parse(decodeURIComponent(sendCall.options.headers['command-args']));

        controller.abort(new DOMException('In-flight abort', 'AbortError'));
        await assert.rejects(pending, (err) => err?.name === 'AbortError');

        release({ status: 200, statusText: 'OK', headers: [], rid: 42 });
        await closeDone.promise;

        const closeCalls = calls.filter((call) => call.command === 'plugin:resources|close');
        assert.deepEqual(closeCalls, [{ command: 'plugin:resources|close', args: { rid: 42 }, options: undefined }]);
        const cancelCalls = calls.filter((call) => call.command === 'cancel_cors_proxy_request');
        assert.deepEqual(cancelCalls, [{
            command: 'cancel_cors_proxy_request',
            args: { requestId: sentMeta.requestId },
            options: undefined,
        }]);
    }

    // 2. Abort after fetch returns a streaming Response aborts body reads and closes rid strictly once.
    {
        const readEntered = Promise.withResolvers();
        const readGate = Promise.withResolvers();
        const closeDone = Promise.withResolvers();
        const { calls, fetch } = createCorsProxyHarness(t, (command) => {
            if (command === 'send_cors_proxy_request') {
                return { status: 200, statusText: 'OK', headers: [['content-type', 'application/octet-stream']], rid: 77 };
            }
            if (command === 'read_bytes') {
                readEntered.resolve();
                return readGate.promise;
            }
            if (command === 'plugin:resources|close') {
                closeDone.resolve();
                return null;
            }
            throw new Error(`Unexpected command: ${command}`);
        });

        const controller = new AbortController();
        const response = await fetch('/proxy/https://api.example.com/mid-stream-abort', {
            method: 'GET',
            signal: controller.signal,
        });
        assert.equal(response.status, 200);

        const reading = response.arrayBuffer();
        await readEntered.promise;
        controller.abort(new DOMException('Stopped mid-stream', 'AbortError'));

        await assert.rejects(reading, (err) => err?.name === 'AbortError');
        readGate.resolve(new Uint8Array([1, 2, 3]).buffer);
        await closeDone.promise;

        const closeCalls = calls.filter((call) => call.command === 'plugin:resources|close');
        assert.deepEqual(closeCalls, [{ command: 'plugin:resources|close', args: { rid: 77 }, options: undefined }]);
    }

    // 3. Explicit ReadableStream.cancel() on the returned Response closes rid strictly once.
    {
        const readGate = Promise.withResolvers();
        const closeDone = Promise.withResolvers();
        const { calls, fetch } = createCorsProxyHarness(t, (command) => {
            if (command === 'send_cors_proxy_request') {
                return { status: 200, statusText: 'OK', headers: [], rid: 88 };
            }
            if (command === 'read_bytes') {
                return readGate.promise;
            }
            if (command === 'plugin:resources|close') {
                closeDone.resolve();
                return null;
            }
            throw new Error(`Unexpected command: ${command}`);
        });

        const response = await fetch('/proxy/https://api.example.com/cancel-body', { method: 'GET' });
        await response.body.cancel('caller done');
        readGate.resolve(new Uint8Array(0).buffer);
        await closeDone.promise;

        const closeCalls = calls.filter((call) => call.command === 'plugin:resources|close');
        assert.deepEqual(closeCalls, [{ command: 'plugin:resources|close', args: { rid: 88 }, options: undefined }]);
    }
});
