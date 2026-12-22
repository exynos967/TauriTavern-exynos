import assert from 'node:assert/strict';
import test from 'node:test';

import { installHostIdentity } from './helpers/host-identity.mjs';
import { createRouteRegistry } from '../src/tauri/main/router.js';
import { registerCorsProxyRoutes } from '../src/tauri/main/routes/cors-proxy-routes.js';

const ORIGIN = 'http://tauri.localhost';

function createProxy(reply) {
    const calls = [];
    const router = createRouteRegistry();
    registerCorsProxyRoutes(router, {
        invokeTransport: async (command, args, options) => {
            calls.push({ command, args, options });
            return reply(command, args);
        },
    });
    const fetch = async (input, init = {}) => {
        const rawUrl = input instanceof Request ? input.url : input;
        const url = new URL(rawUrl, ORIGIN);
        const method = init.method ?? (input instanceof Request ? input.method : 'GET');
        return router.handle({ url, path: url.pathname, method, input, init });
    };
    return { calls, fetch };
}

function sentRequest({ args, options }) {
    return {
        ...JSON.parse(decodeURIComponent(options.headers['cors-proxy-request'])),
        body: [...args],
    };
}

test('/proxy sends the page request to the target in either URL form', async (t) => {
    t.after(installHostIdentity());
    const { calls, fetch } = createProxy(() => ({ status: 204, statusText: 'No Content', headers: [], rid: null }));
    const target = 'https://api.example.com/v1/tts%2Fa?format=mp3&token=a%2Bb';

    for (const path of [`/proxy/${target}`, `/proxy/${encodeURIComponent(target)}`]) {
        await fetch(path, {
            method: 'POST',
            headers: { 'Content-Type': 'application/msgpack', 'X-Voice': 'alto' },
            body: new Uint8Array([0, 255, 254, 128]),
        });
    }
    const form = new FormData();
    form.append('sample', new Blob([new Uint8Array([1, 2, 3])]), 'sample.wav');
    await fetch(`/proxy/${target}`, { method: 'PUT', body: form });

    const [raw, encoded, multipart] = calls.map(sentRequest);
    assert.equal(calls[0].command, 'send_cors_proxy_request');
    assert.equal(typeof raw.requestId, 'string');
    assert.ok(raw.requestId.length > 0);
    assert.equal(typeof encoded.requestId, 'string');
    assert.notEqual(raw.requestId, encoded.requestId);
    const { requestId: _rawId, ...rawWithoutId } = raw;
    const { requestId: _encId, ...encodedWithoutId } = encoded;
    assert.deepEqual(rawWithoutId, encodedWithoutId);
    assert.equal(raw.method, 'POST');
    assert.equal(raw.url, target);
    assert.deepEqual(raw.headers, [['content-type', 'application/msgpack'], ['x-voice', 'alto']]);
    assert.deepEqual(raw.body, [0, 255, 254, 128]);

    const contentType = new Map(multipart.headers).get('content-type');
    assert.match(contentType, /^multipart\/form-data; boundary=/);
    const sent = new Response(new Uint8Array(multipart.body), { headers: { 'Content-Type': contentType } });
    const sample = (await sent.formData()).get('sample');
    assert.deepEqual([...new Uint8Array(await sample.arrayBuffer())], [1, 2, 3]);
});

test('/proxy returns the target response with its body streamed from the host', async (t) => {
    t.after(installHostIdentity());
    const chunks = [new Uint8Array([0, 255]), new Uint8Array([128]), new Uint8Array(0)];
    const { calls, fetch } = createProxy((command) => {
        if (command === 'read_bytes') return chunks.shift().buffer;
        if (command === 'plugin:resources|close') return null;
        return { status: 401, statusText: 'Unauthorized', headers: [['content-type', 'audio/mpeg']], rid: 7 };
    });

    const response = await fetch('/proxy/https://api.example.com/v1/tts', { method: 'POST', body: '{}' });

    assert.equal(response.status, 401);
    assert.equal(response.statusText, 'Unauthorized');
    assert.equal(response.headers.get('content-type'), 'audio/mpeg');
    assert.deepEqual([...new Uint8Array(await response.arrayBuffer())], [0, 255, 128]);
    assert.deepEqual(calls.at(-1), { command: 'plugin:resources|close', args: { rid: 7 }, options: undefined });

    const { fetch: fetchEmpty } = createProxy(() => ({ status: 204, statusText: 'No Content', headers: [], rid: null }));
    assert.equal((await fetchEmpty('/proxy/https://api.example.com/v1/ping', { method: 'HEAD' })).body, null);
});

test('/proxy closes response.rid strictly once if Response construction throws (no double-close)', async (t) => {
    t.after(installHostIdentity());
    const { calls, fetch } = createProxy((command) => {
        if (command === 'plugin:resources|close') return null;
        // Status 204 with a non-null stream body causes `new Response(stream, { status: 204 })` to throw TypeError.
        return { status: 204, statusText: 'No Content', headers: [], rid: 99 };
    });

    await assert.rejects(
        () => fetch('/proxy/https://api.example.com/v1/broken', { method: 'GET' }),
        TypeError,
    );
    await new Promise((resolve) => setTimeout(resolve, 10));
    const closeCalls = calls.filter((call) => call.command === 'plugin:resources|close');
    assert.deepEqual(closeCalls, [{ command: 'plugin:resources|close', args: { rid: 99 }, options: undefined }]);
});

test('/proxy aborts during request.arrayBuffer() without invoking send_cors_proxy_request', async (t) => {
    t.after(installHostIdentity());
    const { calls, fetch } = createProxy(() => ({ status: 200, statusText: 'OK', headers: [], rid: null }));

    const controller = new AbortController();
    const stalledBody = new ReadableStream({
        start() {
            // Never closes until aborted.
        },
    });
    const req = new Request(`${ORIGIN}/proxy/https://api.example.com/upload`, {
        method: 'POST',
        body: stalledBody,
        duplex: 'half',
    });

    const pending = fetch(req, { signal: controller.signal });
    setTimeout(() => controller.abort(new DOMException('Stopped', 'AbortError')), 10);

    await assert.rejects(() => pending, (err) => err?.name === 'AbortError');
    assert.equal(calls.length, 0);
});

test('/proxy aborts in-flight send_cors_proxy_request, invokes cancel_cors_proxy_request, and closes late rid at most once', async (t) => {
    t.after(installHostIdentity());
    let resolveInFlight;
    const { calls, fetch } = createProxy((command) => {
        if (command === 'send_cors_proxy_request') {
            return new Promise((resolve) => { resolveInFlight = resolve; });
        }
        if (command === 'cancel_cors_proxy_request') return true;
        if (command === 'plugin:resources|close') return null;
        throw new Error(`Unexpected command: ${command}`);
    });

    const controller = new AbortController();
    const pending = fetch('/proxy/https://api.example.com/slow', {
        method: 'GET',
        signal: controller.signal,
    });

    await new Promise((resolve) => setTimeout(resolve, 10));
    assert.equal(calls.length, 1);
    assert.equal(calls[0].command, 'send_cors_proxy_request');
    const sentMeta = sentRequest(calls[0]);
    assert.ok(sentMeta.requestId);

    controller.abort(new DOMException('User cancelled', 'AbortError'));
    await assert.rejects(() => pending, (err) => err?.name === 'AbortError');

    const cancelCalls = calls.filter((call) => call.command === 'cancel_cors_proxy_request');
    assert.deepEqual(cancelCalls, [{
        command: 'cancel_cors_proxy_request',
        args: { requestId: sentMeta.requestId },
        options: undefined,
    }]);

    // Simulate backend resolving late with a non-null rid after abort already won the race.
    resolveInFlight({ status: 200, statusText: 'OK', headers: [], rid: 123 });
    await new Promise((resolve) => setTimeout(resolve, 15));

    const closeCalls = calls.filter((call) => call.command === 'plugin:resources|close');
    assert.deepEqual(closeCalls, [{
        command: 'plugin:resources|close',
        args: { rid: 123 },
        options: undefined,
    }]);
});
