import assert from 'node:assert/strict';
import test from 'node:test';
import { installHostIdentity } from './helpers/host-identity.mjs';
import { createByteCommitHandlers } from './helpers/ipc-commit-stub.mjs';
import { installCompatHttp } from '../src/tauri/main/routes/install-compat-http.js';
import { stripJsonl } from '../src/tauri/main/kernel/chat-utils.js';

const trace = 'x-tauritavern-trace-id';

function host(t, invoke, overrides = {}) {
    t.after(installHostIdentity());
    const delegated = [];
    const invalidated = [];
    const target = {
        location: new URL('http://tauri.localhost/'),
        fetch: async (...args) => { delegated.push(args); return new Response('native'); },
        __TAURI_INTERNALS__: { invoke },
        __TAURITAVERN__: { invoke: { safeInvoke: invoke, invalidateAll: key => invalidated.push(key) } },
    };
    globalThis.window = target;
    globalThis.document = { visibilityState: 'visible' };
    t.after(() => { delete globalThis.window; delete globalThis.document; });
    const patch = installCompatHttp({
        safeInvoke: invoke, invokeTransport: invoke, stripJsonl,
        invalidateInvokeAll: key => invalidated.push(key),
        resolveCharacterId: async () => 'Alice',
        ...overrides,
    }, target);
    const post = (path, body = {}, headers) => target.fetch('/api/' + path, { method: 'POST', body: JSON.stringify(body), headers });
    return { target, post, delegated, invalidated, patch };
}

test('only same-origin API misses are intercepted, even on first concurrent lazy hits', async t => {
    const { target, delegated, patch } = host(t, async () => assert.fail('Unexpected IPC'));
    const ajax = [];
    target.jQuery = { ajax: (...args) => ajax.push(args) };
    patch();
    const paths = ['/api/plugins/baibaoku/v1/list', '/api/sd/comfy/workflows', '/api/backends/text-completions/generate',
        '/api/horde/caption-image', '/api/novelai/generate', '/api/tokenizers/remote/kobold/count',
        '/api/tokenizers/remote/textgenerationwebui/encode', '/api/vector/unknown', '/api/characters/unknown'];
    const ids = await Promise.all(paths.map(async path => {
        const response = await target.fetch(path + '?x=1', { method: 'POST' });
        assert.equal(response.status, 404);
        assert.equal(response.statusText, 'Unsupported endpoint: ' + path);
        assert.deepEqual(await response.json(), { error: 'Unsupported endpoint: ' + path });
        return response.headers.get(trace);
    }));
    assert.ok(ids.every(Boolean));
    assert.equal(new Set(ids).size, paths.length);
    assert.equal((await target.fetch('/api/settings/get')).status, 404);
    assert.equal(delegated.length, 0);
    for (const path of ['/css/x.css', '/characters/A.png', '/scripts/extensions/third-party/a.js',
        '/thumbnail', '/user/files/test', '/x/credits', 'https://other.invalid/api/settings/get', 'https://other.invalid/proxy/x']) {
        assert.equal(await (await target.fetch(path)).text(), 'native');
        target.jQuery.ajax(path);
        assert.deepEqual(ajax.at(-1), [path]);
        assert.deepEqual(delegated.at(-1), [path]);
    }
});

test('extension discovery, version, normalized characters and binary settings keep the wire shape', async t => {
    const { target, post } = host(t, async (command, args) => {
        switch (command) {
            case 'get_client_version': return { pkgVersion: '1.2' };
            case 'get_extensions': return [{ name: 'third-party/foo', extension_type: 'Local' }];
            case 'get_extension_version':
                assert.equal(args.extensionName, 'foo');
                return { current_branch_name: 'main', is_up_to_date: true };
            case 'get_sillytavern_settings': return new TextEncoder().encode('{"settings":"{}"}');
            default: throw new Error(command);
        }
    }, { getSingleCharacter: async query => ({ avatar: query.avatar_url }) });
    assert.deepEqual(await (await target.fetch('/version')).json(), { pkgVersion: '1.2' });
    assert.deepEqual(await (await target.fetch('/api/extensions/discover')).json(), [{ name: 'third-party/foo', type: 'local' }]);
    assert.deepEqual(await (await post('extensions/version', { extensionName: 'foo' })).json(), { currentBranchName: 'main', isUpToDate: true });
    assert.deepEqual(await (await post('settings/get')).json(), { settings: '{}' });
    assert.deepEqual(await (await post('characters/get', { avatar_url: 'Alice.png' })).json(), { avatar: 'Alice.png' });
});

test('settings, world info and both chat targets preserve revisions and payloads through chunked IPC', async t => {
    const commits = [];
    const handlers = Object.fromEntries(['settings', 'world_info', 'chat'].map(domain => [
        domain, createByteCommitHandlers(domain, session => { commits.push(session); return { revision: 6 }; }),
    ]));
    const { post, invalidated } = host(t, async (command, args, options) => {
        if (command === 'open_chat_payload_json') return null;
        if (command === 'get_world_info') return new TextEncoder().encode('{"entries":{}}');
        const domain = args.request?.domain ?? options.headers['commit-domain'];
        return handlers[domain][command](args, options);
    });
    const header = 'X-TauriTavern-Settings-Revision';
    assert.equal((await post('settings/save', {}, { [header]: 'bad' })).status, 400);
    assert.equal(commits.length, 0);
    assert.deepEqual(await (await post('settings/save', { name: '测试' }, { [header]: '{"v":4}' })).json(), { revision: 6 });
    assert.deepEqual(commits[0].metadata.expectedRevision, { v: 4 });
    assert.deepEqual(JSON.parse(commits[0].text), { name: '测试' });
    assert.ok(invalidated.includes('get_sillytavern_settings'));
    const book = { name: 'book', data: { entries: {} } };
    assert.deepEqual(await (await post('worldinfo/edit', book, { 'x-world-info-expected-revision': '5' })).json(), { ok: true, revision: 6 });
    assert.equal(commits[1].metadata.expectedRevision, 5);
    assert.deepEqual(JSON.parse(commits[1].text), book);
    assert.ok(invalidated.includes('list_world_info'));
    assert.equal(invalidated.includes('get_world_info'), false);
    assert.deepEqual(await (await post('worldinfo/get', book)).json(), book.data);
    const chat = [{ chat_metadata: {} }, { name: 'Alice', mes: '你好' }];
    for (const [prefix, ref, target] of [
        ['chats/', { avatar_url: 'Alice.png', file_name: 'first.jsonl' }, { kind: 'character', characterId: 'Alice', fileName: 'first' }],
        ['chats/group/', { id: 'group.jsonl' }, { kind: 'group', chatId: 'group' }],
    ]) {
        assert.deepEqual(await (await post(prefix + 'get', ref)).json(), []);
        assert.deepEqual(await (await post(prefix + 'save', { ...ref, chat, expected_revision: 3 })).json(), { ok: true });
        const { metadata, text } = commits.at(-1);
        assert.deepEqual(metadata.target, target);
        assert.equal(metadata.expectedRevision, 3);
        assert.deepEqual(text.trim().split('\n').map(line => JSON.parse(line)), chat);
        assert.ok(invalidated.includes('list_recent_chat_summaries'));
    }
});

test('file and image requests select native actions and preserve validation failures', async t => {
    const { post, target } = host(t, async (command, { request }) =>
        request.action === 'list' ? [request.folder] : { command, ...request });
    const body = new URLSearchParams({ name: 'file.txt', data: '+w==' });
    const request = new Request(new URL('/api/files/upload', target.location), { method: 'POST', body });
    assert.equal((await (await target.fetch(request)).json()).dataBase64, '+w==');
    assert.deepEqual(await (await post('images/list/' + encodeURIComponent('图片 A'))).json(), ['图片 A']);
    assert.equal((await post('images/list/%ff')).status, 400);
    assert.deepEqual(await (await post('files/upload', { name: 'x', data: 'AQ==' })).json(),
        { command: 'user_file_handle', action: 'upload', name: 'x', dataBase64: 'AQ==' });
    assert.equal((await post('images/list/a', { folder: 'b' })).status, 400);
    assert.equal((await post('images/upload', {})).status, 400);
    const image = await (await post('images/upload', { image: 'AA==', format: 'png' })).json();
    assert.equal(image.command, 'user_image_handle');
    assert.equal(image.imageBase64, 'AA==');
});

test('generation uses native status and completion responses, with abortable clones and trace headers', async t => {
    const { target, post } = host(t, async command => {
        if (command === 'get_chat_completions_status') return { data: [{ id: 'sample' }] };
        if (command === 'generate_chat_completion') return { choices: [{ message: { content: 'ok' } }] };
        throw new Error(command);
    });
    const prefix = 'backends/chat-completions/';
    assert.deepEqual(await (await post(prefix + 'status')).json(), { data: [{ id: 'sample' }] });
    const controller = new AbortController();
    const response = await target.fetch('/api/' + prefix + 'generate', {
        method: 'POST', body: '{"type":"quiet","chat_completion_source":"openai"}', signal: controller.signal,
    });
    const copy = response.clone();
    assert.ok(copy.headers.get(trace));
    assert.equal((await response.json()).choices[0].message.content, 'ok');
    controller.abort();
    await assert.rejects(copy.text(), { name: 'AbortError' });
});
