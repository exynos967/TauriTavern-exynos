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

test('writes send the values of the call, whole or in frames', async () => {
    const received = [];
    const commands = [];
    const store = installStore(async (command, args, options) => {
        commands.push(command);
        switch (command) {
            case 'write_extension_store_entry': {
                const headerArgs = JSON.parse(decodeURIComponent(options?.headers?.['command-args'] ?? ''));
                assert.equal(headerArgs.namespace, target.namespace);
                assert.equal(headerArgs.key, target.key);
                assert.equal(Object.hasOwn(headerArgs, 'table'), false);
                received.push(Buffer.from(args));
                return;
            }
            case 'begin_chunked_commit':
                assert.equal(args?.request?.domain, 'extension_store');
                assert.equal(args.request.namespace, target.namespace);
                assert.equal(args.request.key, target.key);
                assert.equal(Object.hasOwn(args.request, 'table'), false);
                return { sessionId: 'write', maxFrameBytes: 100_000 };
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
    async function sentBy(write) {
        await write;
        return {
            bytes: Buffer.concat(received.splice(0)),
            usedCommands: commands.splice(0),
        };
    }

    for (const length of [0, 4, 256 * 1024, 300_000]) {
        const value = { text: 'a'.repeat(length) };
        const savingJson = store.setJson({ ...target, value });
        value.text = 'later edit';
        const jsonResult = await sentBy(savingJson);
        assert.equal(JSON.parse(jsonResult.bytes.toString()).text, 'a'.repeat(length));
        if (jsonResult.bytes.length <= 256 * 1024) {
            assert.deepEqual(jsonResult.usedCommands, ['write_extension_store_entry']);
        } else {
            assert.equal(jsonResult.usedCommands[0], 'begin_chunked_commit');
            assert.equal(jsonResult.usedCommands.at(-1), 'finish_chunked_commit');
        }

        const pattern = Uint8Array.from({ length }, (_, index) => index % 251);
        const backing = Buffer.alloc(length + 2, 7);
        backing.set(pattern, 1);
        const savingBytes = store.setBlob({ ...target, data: backing.subarray(1, length + 1) });
        backing.fill(7);
        const bytesResult = await sentBy(savingBytes);
        assert.deepEqual(bytesResult.bytes, Buffer.from(pattern));
        if (length <= 256 * 1024) {
            assert.deepEqual(bytesResult.usedCommands, ['write_extension_store_entry']);
        } else {
            assert.equal(bytesResult.usedCommands[0], 'begin_chunked_commit');
            assert.equal(bytesResult.usedCommands.at(-1), 'finish_chunked_commit');
        }

        const savingBlob = store.setBlob({ ...target, data: new Blob([pattern]) });
        const blobResult = await sentBy(savingBlob);
        assert.deepEqual(blobResult.bytes, Buffer.from(pattern));
        if (length <= 256 * 1024) {
            assert.deepEqual(blobResult.usedCommands, ['write_extension_store_entry']);
        } else {
            assert.equal(blobResult.usedCommands[0], 'begin_chunked_commit');
            assert.equal(blobResult.usedCommands.at(-1), 'finish_chunked_commit');
        }
    }

    const savingBase64 = store.setBlob({ ...target, data: 'AP+AAQ==' });
    const base64Result = await sentBy(savingBase64);
    assert.deepEqual(base64Result.bytes, Buffer.from([0, 255, 128, 1]));
    assert.deepEqual(base64Result.usedCommands, ['write_extension_store_entry']);
    await assert.rejects(store.setBlob({ ...target, data: 'YR==' }));
});

test('a burst of writes waits its turn instead of sending everything at once', async () => {
    const gate = Promise.withResolvers();
    let sent = 0;
    const store = installStore(async () => {
        sent += 1;
        await gate.promise;
    });

    const burst = Array.from({ length: 100 }, (_, index) => store.setJson({ ...target, key: `${index}`, value: index }));
    await new Promise(resolve => setImmediate(resolve));
    assert.ok(sent > 1 && sent < burst.length);
    gate.resolve();
    await Promise.all(burst);
    assert.equal(sent, burst.length);
});

test('extension store writes forward optional table and chunked commits abort with domain on append error', async () => {
    const calls = [];
    let failAppend = false;
    const store = installStore(async (command, args, options) => {
        calls.push({ command, args, options });
        switch (command) {
            case 'write_extension_store_entry':
                return;
            case 'begin_chunked_commit':
                return { sessionId: 'ext-sess', maxFrameBytes: 100_000 };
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
    assert.equal(calls.length, 1);
    assert.equal(calls[0].command, 'write_extension_store_entry');
    assert.deepEqual(JSON.parse(decodeURIComponent(calls[0].options.headers['command-args'])), {
        namespace: 'ext',
        key: 'k1',
        table: 'custom',
        operation: 'updateJson',
    });

    calls.length = 0;
    const largeValue = { text: 'x'.repeat(300_000) };
    await store.updateJson({ namespace: 'ext', table: 'custom', key: 'k-large', value: largeValue });
    assert.deepEqual(calls[0], {
        command: 'begin_chunked_commit',
        args: {
            request: {
                domain: 'extension_store',
                namespace: 'ext',
                key: 'k-large',
                table: 'custom',
                operation: 'updateJson',
            },
        },
        options: undefined,
    });
    assert.equal(calls[1].options.headers['commit-domain'], 'extension_store');
    assert.deepEqual(calls.at(-1).args, {
        request: {
            domain: 'extension_store',
            sessionId: 'ext-sess',
            expectedSize: Buffer.byteLength(JSON.stringify(largeValue)),
        },
    });

    calls.length = 0;
    failAppend = true;
    await assert.rejects(
        () => store.setJson({ namespace: 'ext', table: '   ', key: 'k2', value: largeValue }),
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
