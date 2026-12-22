import { installHostIdentity } from './helpers/host-identity.mjs';
import assert from 'node:assert/strict';
import test from 'node:test';

import { installExtensionStoreApi } from '../src/tauri/main/api/extension-store.js';

test.beforeEach(t => t.after(installHostIdentity()));

const target = { namespace: 'example', key: 'entry' };

function installStore(invoke) {
    const api = {};
    installExtensionStoreApi(api, { safeInvoke: invoke, invokeTransport: invoke });
    return api.extension.store;
}

test('writes preserve call-time values and normalize Blob inputs', async () => {
    let gate = Promise.withResolvers();
    let received = [];
    const store = installStore(async (command, args, options) => {
        switch (command) {
            case 'begin_chunked_commit':
                assert.equal(args?.request?.domain, 'extension_store');
                assert.equal(args.request.namespace, target.namespace);
                assert.equal(args.request.key, target.key);
                assert.equal(Object.hasOwn(args.request, 'table'), false);
                await gate.promise;
                return { sessionId: 'write', maxFrameBytes: 16 };
            case 'append_chunked_commit_chunk':
                assert.equal(options?.headers?.['commit-domain'], 'extension_store');
                received.push(Buffer.from(args));
                return Number(options.headers.offset) + args.length;
            case 'finish_chunked_commit':
                assert.equal(args?.request?.domain, 'extension_store');
                assert.equal(args.request.sessionId, 'write');
                return;
            default:
                throw new Error(`Unexpected command: ${command}`);
        }
    });

    const value = { text: 'captured value' };
    const savingJson = store.setJson({ ...target, value });
    value.text = 'later edit';
    gate.resolve();
    await savingJson;
    assert.deepEqual(JSON.parse(Buffer.concat(received).toString()), { text: 'captured value' });

    received = [];
    gate = Promise.withResolvers();
    const backing = Uint8Array.of(9, 0, 255, 128, 1, 9);
    const savingBytes = store.setBlob({ ...target, data: backing.subarray(1, 5) });
    backing.fill(7);
    gate.resolve();
    await savingBytes;
    assert.deepEqual(Buffer.concat(received), Buffer.from([0, 255, 128, 1]));

    received = [];
    await store.setBlob({ ...target, data: 'AP+AAQ==' });
    assert.deepEqual(Buffer.concat(received), Buffer.from([0, 255, 128, 1]));
    await assert.rejects(store.setBlob({ ...target, data: 'YR==' }));

    received = [];
    await store.setBlob({ ...target, data: new Blob() });
    assert.equal(Buffer.concat(received).length, 0);
});

test('extension store chunked commits forward optional table and abort with domain on append error', async () => {
    const calls = [];
    let failAppend = false;
    const store = installStore(async (command, args, options) => {
        calls.push({ command, args, options });
        switch (command) {
            case 'begin_chunked_commit':
                return { sessionId: 'ext-sess', maxFrameBytes: 64 };
            case 'append_chunked_commit_chunk':
                if (failAppend) throw new Error('append boom');
                return Number(options.headers.offset) + args.byteLength;
            case 'finish_chunked_commit':
            case 'abort_chunked_commit':
                return;
            default:
                throw new Error(`Unexpected command: ${command}`);
        }
    });

    await store.updateJson({ namespace: 'ext', table: 'custom', key: 'k1', value: { ok: 1 } });
    assert.deepEqual(calls[0], {
        command: 'begin_chunked_commit',
        args: {
            request: {
                domain: 'extension_store',
                namespace: 'ext',
                key: 'k1',
                table: 'custom',
                operation: 'updateJson',
            },
        },
        options: undefined,
    });
    assert.equal(calls[1].options.headers['commit-domain'], 'extension_store');
    assert.deepEqual(calls[2].args, {
        request: {
            domain: 'extension_store',
            sessionId: 'ext-sess',
            expectedSize: Buffer.byteLength('{"ok":1}'),
        },
    });

    calls.length = 0;
    failAppend = true;
    await assert.rejects(
        () => store.setJson({ namespace: 'ext', table: '   ', key: 'k2', value: { fail: true } }),
        /append boom/,
    );
    assert.equal(Object.hasOwn(calls[0].args.request, 'table'), false);
    assert.deepEqual(calls.at(-1), {
        command: 'abort_chunked_commit',
        args: { request: { domain: 'extension_store', sessionId: 'ext-sess' } },
        options: undefined,
    });
});

test('JSON lookup distinguishes missing from null and rejects malformed UTF-8', async () => {
    let chunks;
    const store = installStore(async (command, args) => {
        switch (command) {
            case 'open_extension_store_entry':
                if (args.key === 'missing') return null;
                chunks = args.key === 'null'
                    ? [Buffer.from('nu'), Buffer.from('ll'), new Uint8Array()]
                    : [Uint8Array.of(34, 255, 34), new Uint8Array()];
                return { readerId: 1, mimeType: 'application/json' };
            case 'read_bytes':
                return chunks.shift();
            case 'plugin:resources|close':
                return;
            default:
                throw new Error(`Unexpected command: ${command}`);
        }
    });

    assert.deepEqual(await store.tryGetJson({ ...target, key: 'missing' }), { found: false });
    assert.deepEqual(await store.tryGetJson({ ...target, key: 'null' }), { found: true, value: null });
    await assert.rejects(store.getJson({ ...target, key: 'invalid-utf8' }));
});
