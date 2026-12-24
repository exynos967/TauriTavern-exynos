import assert from 'node:assert/strict';
import { registerHooks } from 'node:module';
import test from 'node:test';

const BRIDGE_STUB_KEY = '__TT_DEV_SW_BRIDGE_STUB__';
let nextSwCaseId = 0;
let nextBootstrapCaseId = 0;

const moduleHook = registerHooks({
    resolve(specifier, context, nextResolve) {
        if (context.parentURL?.includes('/src/dev-sw-bootstrap.js') && specifier === './tauri-bridge.js') {
            return { url: 'tt-dev-sw-test:tauri-bridge.js', shortCircuit: true };
        }
        return nextResolve(specifier, context);
    },
    load(url, context, nextLoad) {
        if (url === 'tt-dev-sw-test:tauri-bridge.js') {
            return {
                format: 'module',
                shortCircuit: true,
                source: `
                    export function convertFileSrc(path, protocol) {
                        return globalThis.${BRIDGE_STUB_KEY}.convertFileSrc(path, protocol);
                    }
                    export function invoke(command, args) {
                        return globalThis.${BRIDGE_STUB_KEY}.invoke(command, args);
                    }
                `,
            };
        }
        return nextLoad(url, context);
    },
});

test.after(() => {
    moduleHook.deregister();
    delete globalThis[BRIDGE_STUB_KEY];
});

/** @type {WeakMap<object, Array<Map<string, PropertyDescriptor | undefined>>>} */
const globalOverrideStacks = new WeakMap();

function overrideGlobals(t, overrides) {
    let stack = globalOverrideStacks.get(t);
    if (!stack) {
        stack = [];
        globalOverrideStacks.set(t, stack);
        t.after(() => {
            while (stack.length > 0) {
                const previous = stack.pop();
                for (const [key, desc] of previous.entries()) {
                    if (desc) {
                        Object.defineProperty(globalThis, key, desc);
                    } else {
                        delete globalThis[key];
                    }
                }
            }
        });
    }

    const previous = new Map();
    for (const [key, value] of Object.entries(overrides)) {
        previous.set(key, Object.getOwnPropertyDescriptor(globalThis, key));
        Object.defineProperty(globalThis, key, {
            configurable: true,
            writable: true,
            value,
        });
    }
    stack.push(previous);
}

function createFakeClock() {
    let now = 0;
    let nextId = 1;
    /** @type {Map<number, { fireAt: number; callback: Function }>} */
    const timers = new Map();
    let clearedCount = 0;

    return {
        setTimeout(callback, delay = 0, ...args) {
            const id = nextId++;
            timers.set(id, {
                fireAt: now + Math.max(0, Number(delay) || 0),
                callback: () => callback(...args),
            });
            return id;
        },
        clearTimeout(id) {
            if (timers.delete(id)) {
                clearedCount += 1;
            }
        },
        pendingCount() {
            return timers.size;
        },
        clearedCount() {
            return clearedCount;
        },
        tick(ms) {
            const target = now + ms;
            while (true) {
                let earliestId = null;
                let earliest = null;
                for (const [id, entry] of timers.entries()) {
                    if (entry.fireAt <= target && (!earliest || entry.fireAt < earliest.fireAt)) {
                        earliest = entry;
                        earliestId = id;
                    }
                }
                if (earliestId === null) {
                    break;
                }
                timers.delete(earliestId);
                now = earliest.fireAt;
                earliest.callback();
            }
            now = target;
        },
    };
}

function createObservableMessageChannelClass() {
    /** @type {Array<{ port1: any; port2: any }>} */
    const channels = [];

    class FakeMessagePort {
        constructor() {
            this.onmessage = null;
            this.onmessageerror = null;
            this.closed = false;
            this.closeCalls = 0;
            this._peer = null;
        }
        postMessage(data) {
            if (this.closed || this._peer?.closed) {
                return;
            }
            const peer = this._peer;
            queueMicrotask(() => {
                if (!peer.closed && typeof peer.onmessage === 'function') {
                    peer.onmessage({ data });
                }
            });
        }
        triggerMessageError() {
            if (!this.closed && typeof this.onmessageerror === 'function') {
                this.onmessageerror(new Event('messageerror'));
            }
        }
        close() {
            this.closed = true;
            this.closeCalls += 1;
        }
    }

    class ObservableMessageChannel {
        constructor() {
            this.port1 = new FakeMessagePort();
            this.port2 = new FakeMessagePort();
            this.port1._peer = this.port2;
            this.port2._peer = this.port1;
            channels.push(this);
        }
    }

    return { ObservableMessageChannel, channels };
}

async function flushMicrotasks(rounds = 8) {
    for (let i = 0; i < rounds; i += 1) {
        await Promise.resolve();
    }
}

async function createServiceWorkerHarness(t, {
    swHref = 'http://localhost:1430/tt-ext-sw.js?base=http%3A%2F%2Ftt-ext.localhost%2F',
    fetchImpl = async () => new Response('ok', { status: 200 }),
    clients = [],
    clock = createFakeClock(),
} = {}) {
    const listeners = new Map();
    const { ObservableMessageChannel, channels } = createObservableMessageChannelClass();
    const clientMap = new Map(clients.map((client) => [client.id, client]));
    const warnings = [];
    const originalWarn = console.warn;
    console.warn = (...args) => warnings.push(args);
    t.after(() => { console.warn = originalWarn; });

    const swUrl = new URL(swHref);
    const fakeSelf = {
        location: { href: swUrl.href, origin: swUrl.origin },
        addEventListener(type, listener) {
            if (!listeners.has(type)) listeners.set(type, []);
            listeners.get(type).push(listener);
        },
        skipWaiting: async () => {},
        clients: {
            claim: async () => {},
            get: async (id) => clientMap.get(id) ?? null,
            matchAll: async () => Array.from(clientMap.values()),
        },
    };

    overrideGlobals(t, {
        self: fakeSelf,
        fetch: fetchImpl,
        MessageChannel: ObservableMessageChannel,
        setTimeout: clock.setTimeout,
        clearTimeout: clock.clearTimeout,
    });

    nextSwCaseId += 1;
    await import(`../src/tt-ext-sw.js?case=${nextSwCaseId}`);

    function dispatchFetch(request, { clientId = null } = {}) {
        let respondedPromise = null;
        let responded = false;
        const event = {
            request,
            clientId,
            respondWith(promise) {
                responded = true;
                respondedPromise = Promise.resolve(promise);
            },
        };
        for (const handler of listeners.get('fetch') ?? []) {
            handler(event);
        }
        return { responded, promise: respondedPromise };
    }

    function dispatchMessage(data, source = null) {
        const waits = [];
        const event = {
            data,
            source,
            waitUntil(promise) {
                waits.push(Promise.resolve(promise));
            },
        };
        for (const handler of listeners.get('message') ?? []) {
            handler(event);
        }
        return Promise.all(waits);
    }

    return {
        clock,
        channels,
        warnings,
        setClients(nextClients) {
            clientMap.clear();
            for (const client of nextClients) {
                clientMap.set(client.id, client);
            }
        },
        dispatchFetch,
        dispatchMessage,
    };
}

function createFakeStorage(initial = {}) {
    const map = new Map(Object.entries(initial));
    return {
        getItem: (key) => (map.has(key) ? map.get(key) : null),
        setItem: (key, value) => { map.set(key, String(value)); },
        removeItem: (key) => { map.delete(key); },
    };
}

test('tt-ext-sw enforces same-origin guard, routes all managed web-asset paths, and strips unforwarded headers', async (t) => {
    const fetchCalls = [];
    const sw = await createServiceWorkerHarness(t, {
        fetchImpl: async (url, init) => {
            fetchCalls.push({ url, init });
            return new Response('asset-body', { status: 200, headers: { 'x-served': 'direct' } });
        },
    });

    // Cross-origin requests (even on proxied paths) MUST NOT be intercepted.
    for (const ignoredUrl of [
        'https://other.example/characters/Alice.png',
        'https://other.example/css/user.css',
        'http://localhost:1430/index.html',
        'http://localhost:1430/scripts/extensions/built-in/foo.js',
        'http://localhost:1430/api/settings/get',
        'http://localhost:1430/css/style.css',
        'http://localhost:1430/thumbnail/nested',
        'http://localhost:1430/characters',
        'http://localhost:1430/user/other/a.txt',
    ]) {
        const result = sw.dispatchFetch(new Request(ignoredUrl));
        assert.equal(result.responded, false, `must not proxy ${ignoredUrl}`);
    }
    assert.equal(fetchCalls.length, 0);

    // Every managed same-origin path IS intercepted and rewritten to the configured tt-ext base URL.
    const proxiedPaths = [
        '/css/user.css?v=1',
        '/thumbnail?type=avatar&file=alice.png',
        '/scripts/extensions/third-party/my-ext/index.js',
        '/characters/Alice.png',
        '/backgrounds/room.jpg',
        '/assets/font.woff2',
        '/user/images/pic.png',
        '/user/files/note.txt',
        '/User%20Avatars/me.png',
        '/User Avatars/space.png',
    ];

    for (const path of proxiedPaths) {
        const req = new Request(`http://localhost:1430${path}`, {
            headers: {
                Range: 'bytes=0-15',
                Authorization: 'Bearer secret-token',
                'X-Custom-Header': 'drop-me',
            },
        });
        const result = sw.dispatchFetch(req);
        assert.equal(result.responded, true, `must proxy ${path}`);
        const response = await result.promise;
        assert.equal(response.status, 200);
        assert.equal(await response.text(), 'asset-body');
    }

    assert.equal(fetchCalls.length, proxiedPaths.length);
    assert.equal(fetchCalls[0].url, 'http://tt-ext.localhost/css/user.css?v=1');
    assert.equal(fetchCalls[1].url, 'http://tt-ext.localhost/thumbnail?type=avatar&file=alice.png');
    assert.equal(fetchCalls[0].init.credentials, 'omit');
    assert.equal(fetchCalls[0].init.headers.get('range'), 'bytes=0-15');
    assert.equal(fetchCalls[0].init.headers.has('authorization'), false);
    assert.equal(fetchCalls[0].init.headers.has('x-custom-header'), false);
});

test('tt-ext-sw routes conditional headers via IPC client bridge without calling direct fetch, and handles 204/205/304 null bodies', async (t) => {
    const fetchCalls = [];
    const clientRequests = [];
    const responsesByStatus = [
        { status: 304, statusText: 'Not Modified', headers: [['etag', '"v1"']], body: new Uint8Array([1, 2, 3]).buffer },
        { status: 204, statusText: 'No Content', headers: [['x-tag', 'a']], body: new Uint8Array([4, 5]).buffer },
        { status: 205, statusText: 'Reset Content', headers: [['x-tag', 'b']], body: new Uint8Array([6]).buffer },
    ];

    const appClient = {
        id: 'app-main',
        url: 'http://localhost:1430/',
        focused: true,
        visibilityState: 'visible',
        frameType: 'top-level',
        postMessage(data, [port]) {
            clientRequests.push(data);
            const next = responsesByStatus.shift();
            port.postMessage({ ok: true, ...next });
        },
    };

    const sw = await createServiceWorkerHarness(t, {
        clients: [appClient],
        fetchImpl: async (url, init) => {
            fetchCalls.push({ url, init });
            return {
                status: 304,
                statusText: 'Not Modified',
                headers: new Headers({ etag: '"direct-v1"' }),
                body: new ReadableStream({
                    start(controller) {
                        controller.enqueue(new Uint8Array([9, 9]));
                        controller.close();
                    },
                }),
            };
        },
    });

    // Conditional headers (if-none-match, if-modified-since, if-range) MUST bypass direct fetch and set requiresIpc: true.
    for (const [headerName, headerValue, expectedStatus] of [
        ['If-None-Match', '"v1"', 304],
        ['If-Modified-Since', 'Wed, 21 Oct 2015 07:28:00 GMT', 204],
        ['If-Range', '"v1"', 205],
    ]) {
        const req = new Request('http://localhost:1430/characters/Alice.png', {
            headers: { [headerName]: headerValue },
        });
        const { responded, promise } = sw.dispatchFetch(req);
        assert.equal(responded, true);
        const res = await promise;
        assert.equal(res.status, expectedStatus);
        assert.equal(res.body, null);
    }

    assert.equal(fetchCalls.length, 0, 'conditional requests must never hit direct fetch');
    assert.equal(clientRequests.length, 3);
    assert.equal(clientRequests.every((req) => req.requiresIpc === true), true);
    assert.deepEqual(clientRequests[0].headers, [['if-none-match', '"v1"']]);

    // Conditional requests must NOT trip the proxyViaClient latch: a subsequent plain GET still uses direct fetch,
    // and direct fetch also converts 304/204/205 responses into null-body Responses cleanly.
    const plainRes = await sw.dispatchFetch(new Request('http://localhost:1430/characters/Alice.png')).promise;
    assert.equal(fetchCalls.length, 1);
    assert.equal(plainRes.status, 304);
    assert.equal(plainRes.headers.get('etag'), '"direct-v1"');
    assert.equal(plainRes.body, null);
});

test('tt-ext-sw latches direct fetch failures to client bridge for subsequent requests', async (t) => {
    let directFetchAttempts = 0;
    const clientRequests = [];

    const appClient = {
        id: 'app-main',
        url: 'http://localhost:1430/',
        focused: true,
        visibilityState: 'visible',
        frameType: 'top-level',
        postMessage(data, [port]) {
            clientRequests.push(data);
            const payload = new TextEncoder().encode(`bridged:${data.pathname}`).buffer;
            port.postMessage({
                ok: true,
                status: 200,
                statusText: 'OK',
                headers: [['content-type', 'text/plain']],
                body: payload,
            });
        },
    };

    const sw = await createServiceWorkerHarness(t, {
        clients: [appClient],
        fetchImpl: async () => {
            directFetchAttempts += 1;
            throw new TypeError('WebKit custom scheme fetch failed');
        },
    });

    // First request hits direct fetch, catches failure, latches proxyViaClient, and succeeds via client bridge.
    const first = await sw.dispatchFetch(new Request('http://localhost:1430/css/user.css')).promise;
    assert.equal(first.status, 200);
    assert.equal(await first.text(), 'bridged:/css/user.css');
    assert.equal(directFetchAttempts, 1);
    assert.equal(sw.warnings.length, 1);
    assert.equal(clientRequests[0].requiresIpc, false);

    // Second normal request MUST skip direct fetch completely due to the failure latch.
    const second = await sw.dispatchFetch(new Request('http://localhost:1430/user/files/second.txt')).promise;
    assert.equal(second.status, 200);
    assert.equal(await second.text(), 'bridged:/user/files/second.txt');
    assert.equal(directFetchAttempts, 1, 'failure latch must prevent repeated failing direct fetches');
    assert.equal(clientRequests.length, 2);
    assert.equal(clientRequests[1].requiresIpc, false);
});

test('tt-ext-sw deprioritizes third-party extension clients, prioritizes announced bridge client, and falls through on client error', async (t) => {
    const attemptOrder = [];

    // Focused + visible + top-level third-party extension client (+80 - 100 = -20) MUST still rank below
    // an unfocused, hidden, nested main-app client (0).
    let extShouldFail = false;
    const thirdPartyClient = {
        id: 'ext-client',
        url: 'http://localhost:1430/scripts/extensions/third-party/some-ext/frame.html',
        focused: true,
        visibilityState: 'visible',
        frameType: 'top-level',
        postMessage(_data, [port]) {
            attemptOrder.push('ext-client');
            if (extShouldFail) {
                port.postMessage({ ok: false, error: 'ext bridge busy' });
                return;
            }
            port.postMessage({
                ok: true,
                status: 200,
                statusText: 'OK',
                headers: [],
                body: new TextEncoder().encode('from-third-party').buffer,
            });
        },
    };

    let mainShouldFail = false;
    const hiddenMainClient = {
        id: 'app-hidden',
        url: 'http://localhost:1430/',
        focused: false,
        visibilityState: 'hidden',
        frameType: 'nested',
        postMessage(_data, [port]) {
            attemptOrder.push('app-hidden');
            if (mainShouldFail) {
                port.postMessage({ ok: false, error: 'main bridge busy' });
                return;
            }
            port.postMessage({
                ok: true,
                status: 200,
                statusText: 'OK',
                headers: [],
                body: new TextEncoder().encode('from-main').buffer,
            });
        },
    };

    const sw = await createServiceWorkerHarness(t, {
        clients: [thirdPartyClient, hiddenMainClient],
        fetchImpl: async () => { throw new TypeError('force client bridge'); },
    });

    // 1. Main app client is selected before focused/visible/top-level third-party extension client.
    const res1 = await sw.dispatchFetch(new Request('http://localhost:1430/css/user.css')).promise;
    assert.equal(await res1.text(), 'from-main');
    assert.deepEqual(attemptOrder, ['app-hidden']);

    // 2. When main app client returns error, bridge falls through to next candidate.
    attemptOrder.length = 0;
    mainShouldFail = true;
    const res2 = await sw.dispatchFetch(new Request('http://localhost:1430/css/user.css')).promise;
    assert.equal(await res2.text(), 'from-third-party');
    assert.deepEqual(attemptOrder, ['app-hidden', 'ext-client']);

    // 3. Announcing a ready bridge client via tt-ext-proxy-ready puts it first and deduplicates it across all 3 sources
    //    (proxyBridgeClientId, clients.matchAll, and event.clientId).
    attemptOrder.length = 0;
    mainShouldFail = false;
    let announcedShouldFail = false;
    const announcedClient = {
        id: 'announced-bridge',
        url: 'http://localhost:1430/',
        focused: false,
        visibilityState: 'hidden',
        frameType: 'nested',
        postMessage(_data, [port]) {
            attemptOrder.push('announced-bridge');
            if (announcedShouldFail) {
                port.postMessage({ ok: false, error: 'announced bridge busy' });
                return;
            }
            port.postMessage({
                ok: true,
                status: 200,
                statusText: 'OK',
                headers: [],
                body: new TextEncoder().encode('from-announced').buffer,
            });
        },
    };
    sw.setClients([thirdPartyClient, hiddenMainClient, announcedClient]);
    await sw.dispatchMessage({ type: 'tt-ext-proxy-ready' }, { id: 'announced-bridge' });

    const res3 = await sw.dispatchFetch(
        new Request('http://localhost:1430/css/user.css'),
        { clientId: 'announced-bridge' },
    ).promise;
    assert.equal(await res3.text(), 'from-announced');
    assert.deepEqual(attemptOrder, ['announced-bridge']);

    // When announced-bridge fails, dedup must prevent retrying it from matchAll and fall straight through to app-hidden.
    attemptOrder.length = 0;
    announcedShouldFail = true;
    const res4 = await sw.dispatchFetch(
        new Request('http://localhost:1430/css/user.css'),
        { clientId: 'announced-bridge' },
    ).promise;
    assert.equal(await res4.text(), 'from-main');
    assert.deepEqual(attemptOrder, ['announced-bridge', 'app-hidden']);

    // When all candidates fail, announced-bridge is still tried strictly once (neither matchAll nor event.clientId duplicates it).
    attemptOrder.length = 0;
    mainShouldFail = true;
    extShouldFail = true;
    await assert.rejects(
        sw.dispatchFetch(
            new Request('http://localhost:1430/css/user.css'),
            { clientId: 'announced-bridge' },
        ).promise,
        /ext bridge busy/,
    );
    assert.deepEqual(attemptOrder, ['announced-bridge', 'app-hidden', 'ext-client']);
});

test('tt-ext-sw MessageChannel timeout, messageerror, postMessage throw, and success all clean up timers and port handlers deterministically', async (t) => {
    const clock = createFakeClock();
    const capturedPorts = [];

    const silentClient = {
        id: 'silent-client',
        url: 'http://localhost:1430/',
        focused: true,
        visibilityState: 'visible',
        frameType: 'top-level',
        postMessage(_data, [port]) {
            capturedPorts.push(port);
            // Intentionally never responds.
        },
    };

    const sw = await createServiceWorkerHarness(t, {
        clients: [silentClient],
        clock,
        fetchImpl: async () => { throw new TypeError('direct fetch unavailable'); },
    });

    // 1. Timeout at 8000ms rejects, closes port1, clears handlers, and ignores any late response.
    const timedOutFetch = sw.dispatchFetch(new Request('http://localhost:1430/css/user.css')).promise;
    await flushMicrotasks();
    assert.equal(clock.pendingCount(), 1);
    const timeoutChannel = sw.channels.at(-1);
    assert.equal(timeoutChannel.port1.closed, false);

    clock.tick(7999);
    await flushMicrotasks();
    assert.equal(clock.pendingCount(), 1);
    assert.equal(timeoutChannel.port1.closed, false);

    clock.tick(1);
    await assert.rejects(timedOutFetch, /Service Worker client bridge timed out \(8000ms\)/);
    assert.equal(clock.pendingCount(), 0);
    assert.equal(timeoutChannel.port1.closed, true);
    assert.equal(timeoutChannel.port1.closeCalls, 1);
    assert.equal(timeoutChannel.port1.onmessage, null);
    assert.equal(timeoutChannel.port1.onmessageerror, null);

    // Late reply after timeout must be a safe no-op.
    capturedPorts[0].postMessage({ ok: true, status: 200, statusText: 'OK', headers: [], body: new ArrayBuffer(0) });
    await flushMicrotasks();
    assert.equal(timeoutChannel.port1.closeCalls, 1);

    // 2. Successful reply clears timeout and closes port1 cleanly.
    const fastClient = {
        id: 'fast-client',
        url: 'http://localhost:1430/',
        focused: true,
        visibilityState: 'visible',
        frameType: 'top-level',
        postMessage(_data, [port]) {
            port.postMessage({
                ok: true,
                status: 200,
                statusText: 'OK',
                headers: [],
                body: new TextEncoder().encode('fast').buffer,
            });
        },
    };
    sw.setClients([fastClient]);
    const fastRes = await sw.dispatchFetch(new Request('http://localhost:1430/css/user.css')).promise;
    assert.equal(await fastRes.text(), 'fast');
    const successChannel = sw.channels.at(-1);
    assert.equal(clock.pendingCount(), 0);
    assert.equal(successChannel.port1.closed, true);
    assert.equal(successChannel.port1.onmessage, null);
    assert.equal(successChannel.port1.onmessageerror, null);

    // 3. port1.onmessageerror and synchronous client.postMessage throw both clean up timer and port1.
    sw.setClients([{
        id: 'err-client',
        url: 'http://localhost:1430/',
        focused: true,
        visibilityState: 'visible',
        frameType: 'top-level',
        postMessage() {
            throw new Error('postMessage failed');
        },
    }]);
    await assert.rejects(
        sw.dispatchFetch(new Request('http://localhost:1430/css/user.css')).promise,
        /postMessage failed/,
    );
    const throwChannel = sw.channels.at(-1);
    assert.equal(clock.pendingCount(), 0);
    assert.equal(throwChannel.port1.closed, true);
    assert.equal(throwChannel.port1.onmessage, null);
    assert.equal(throwChannel.port1.onmessageerror, null);

    sw.setClients([silentClient]);
    const msgErrFetch = sw.dispatchFetch(new Request('http://localhost:1430/css/user.css')).promise;
    await flushMicrotasks();
    const msgErrChannel = sw.channels.at(-1);
    msgErrChannel.port1.triggerMessageError();
    await assert.rejects(msgErrFetch, /Service Worker proxy fetch is disabled/);
    assert.equal(clock.pendingCount(), 0);
    assert.equal(msgErrChannel.port1.closed, true);
    assert.equal(msgErrChannel.port1.onmessage, null);
    assert.equal(msgErrChannel.port1.onmessageerror, null);
});

test('dev-sw-bootstrap enforces origin guard, rebinds stale session controllers, and proxies IPC vs direct fetch requests end-to-end', async (t) => {
    const trackedGlobalKeys = ['window', 'navigator', 'location', 'document', 'sessionStorage'];
    const preTestDescriptors = new Map(
        trackedGlobalKeys.map((key) => [key, Object.getOwnPropertyDescriptor(globalThis, key)]),
    );

    await t.test('origin guard, stale controller rebind, and proxy routing', async (subT) => {
    // 1. Origin mismatch aborts installation completely.
    {
        let registerCalled = false;
        const storage = createFakeStorage();
        const fakeWindow = { stop() {}, location: { reload() {} } };
        overrideGlobals(subT, {
            window: fakeWindow,
            location: new URL('http://tauri.localhost/'),
            document: { currentScript: { dataset: { devServerOrigin: 'http://localhost:1430' } } },
            sessionStorage: storage,
            navigator: {
                serviceWorker: {
                    register: async () => { registerCalled = true; },
                },
            },
        });
        nextBootstrapCaseId += 1;
        await import(`../src/dev-sw-bootstrap.js?case=${nextBootstrapCaseId}`);
        assert.equal(registerCalled, false);
        assert.equal(fakeWindow.__TAURITAVERN_DEV_SW_READY__, undefined);
        assert.equal(storage.getItem('tauritavern:dev-sw-session'), null);
    }

    // 2. New session with pre-existing controller stops page, unregisters stale SWs, and reloads.
    {
        let stopped = false;
        let reloaded = false;
        let unregisteredCount = 0;
        let registerCalled = false;
        const storage = createFakeStorage();
        const fakeWindow = {
            stop() { stopped = true; },
            location: { reload() { reloaded = true; } },
        };
        overrideGlobals(subT, {
            window: fakeWindow,
            location: new URL('http://localhost:1430/'),
            document: { currentScript: { dataset: { devServerOrigin: 'http://localhost:1430' } } },
            sessionStorage: storage,
            navigator: {
                serviceWorker: {
                    controller: { postMessage() {} },
                    getRegistrations: async () => [
                        { unregister: async () => { unregisteredCount += 1; return true; } },
                        { unregister: async () => { unregisteredCount += 1; return true; } },
                    ],
                    register: async () => { registerCalled = true; },
                },
            },
        });
        nextBootstrapCaseId += 1;
        await import(`../src/dev-sw-bootstrap.js?case=${nextBootstrapCaseId}`);
        await flushMicrotasks();

        assert.equal(stopped, true);
        assert.equal(unregisteredCount, 2);
        assert.equal(reloaded, true);
        assert.equal(registerCalled, false);
        assert.equal(storage.getItem('tauritavern:dev-sw-session'), 'active');
    }

    // 3. Active session installs SW, routes conditional requests via invoke('read_dev_web_resource'),
    // routes non-IPC requests via fetch(tt-ext base), and returns error envelopes on failure.
    {
        const clock = createFakeClock();
        const swEvents = new EventTarget();
        const postedToActive = [];
        const registeredUrls = [];
        const invokeCalls = [];
        const fetchCalls = [];
        const activeWorker = {
            postMessage(msg) {
                postedToActive.push(msg);
            },
        };
        const registration = { active: activeWorker };
        swEvents.controller = null;
        swEvents.ready = Promise.resolve(registration);
        swEvents.register = async (url, opts) => {
            registeredUrls.push({ url, opts });
            return registration;
        };

        globalThis[BRIDGE_STUB_KEY] = {
            convertFileSrc: (_path, protocol) => `${protocol}://localhost/`,
            invoke: async (command, args) => {
                invokeCalls.push({ command, args });
                if (args.request.pathname === '/user/files/fail.txt') {
                    throw new Error('ipc boom');
                }
                return {
                    status: 304,
                    statusText: 'Not Modified',
                    headers: [['etag', '"ipc-etag"']],
                    body: [],
                };
            },
        };

        const fakeWindow = { stop() {}, location: { reload() {} } };
        overrideGlobals(subT, {
            window: fakeWindow,
            location: new URL('http://localhost:1430/'),
            document: { currentScript: { dataset: { devServerOrigin: 'http://localhost:1430' } } },
            sessionStorage: createFakeStorage({ 'tauritavern:dev-sw-session': 'active' }),
            navigator: { serviceWorker: swEvents },
            fetch: async (url, init) => {
                fetchCalls.push({ url: String(url), init });
                return new Response('fetched-body', { status: 200, headers: { 'x-src': 'fetch' } });
            },
            setTimeout: clock.setTimeout,
            clearTimeout: clock.clearTimeout,
        });

        nextBootstrapCaseId += 1;
        await import(`../src/dev-sw-bootstrap.js?case=${nextBootstrapCaseId}`);
        await flushMicrotasks();

        assert.deepEqual(registeredUrls, [{
            url: '/tt-ext-sw.js?base=tt-ext%3A%2F%2Flocalhost%2F',
            opts: { scope: '/' },
        }]);
        assert.deepEqual(postedToActive, [{ type: 'tt-ext-claim' }]);

        // Uncontrolled claim fallback resolves deterministically at 5000ms without hanging.
        let readyResolved = false;
        fakeWindow.__TAURITAVERN_DEV_SW_READY__.then(() => { readyResolved = true; });
        clock.tick(4999);
        await flushMicrotasks();
        assert.equal(readyResolved, false);
        swEvents.controller = activeWorker;
        clock.tick(1);
        await fakeWindow.__TAURITAVERN_DEV_SW_READY__;
        assert.equal(readyResolved, true);
        assert.deepEqual(postedToActive.at(-1), { type: 'tt-ext-proxy-ready' });

        // Proxy request with requiresIpc: true -> calls invoke('read_dev_web_resource').
        const ipcReply = Promise.withResolvers();
        const ipcPort = { postMessage: (msg) => ipcReply.resolve(msg) };
        const ipcEvent = new Event('message');
        Object.assign(ipcEvent, {
            data: {
                type: 'tt-ext-proxy-request',
                pathname: '/characters/Alice.png',
                search: '?v=2',
                method: 'GET',
                headers: [['if-none-match', '"ipc-etag"']],
                cache: 'default',
                requiresIpc: true,
            },
            ports: [ipcPort],
        });
        swEvents.dispatchEvent(ipcEvent);
        const ipcResult = await ipcReply.promise;
        assert.equal(ipcResult.ok, true);
        assert.equal(ipcResult.status, 304);
        assert.deepEqual(ipcResult.headers, [['etag', '"ipc-etag"']]);
        assert.equal(ipcResult.body.byteLength, 0);
        assert.deepEqual(invokeCalls, [{
            command: 'read_dev_web_resource',
            args: {
                request: {
                    pathname: '/characters/Alice.png',
                    search: '?v=2',
                    method: 'GET',
                    headers: [['if-none-match', '"ipc-etag"']],
                },
            },
        }]);
        assert.equal(fetchCalls.length, 0);

        // Proxy request with requiresIpc: false -> calls fetch against tt-ext base URL.
        const fetchReply = Promise.withResolvers();
        const fetchPort = { postMessage: (msg) => fetchReply.resolve(msg) };
        const fetchEvent = new Event('message');
        Object.assign(fetchEvent, {
            data: {
                type: 'tt-ext-proxy-request',
                pathname: '/css/user.css',
                search: '',
                method: 'GET',
                headers: [],
                cache: 'no-store',
                requiresIpc: false,
            },
            ports: [fetchPort],
        });
        swEvents.dispatchEvent(fetchEvent);
        const fetchResult = await fetchReply.promise;
        assert.equal(fetchResult.ok, true);
        assert.equal(fetchResult.status, 200);
        assert.equal(new TextDecoder().decode(fetchResult.body), 'fetched-body');
        assert.equal(fetchCalls[0].url, 'tt-ext://localhost/css/user.css');
        assert.equal(fetchCalls[0].init.credentials, 'omit');

        // Proxy failure posts { ok: false, error }.
        const errReply = Promise.withResolvers();
        const errPort = { postMessage: (msg) => errReply.resolve(msg) };
        const errEvent = new Event('message');
        Object.assign(errEvent, {
            data: {
                type: 'tt-ext-proxy-request',
                pathname: '/user/files/fail.txt',
                search: '',
                method: 'GET',
                headers: [['if-none-match', '"x"']],
                cache: 'default',
                requiresIpc: true,
            },
            ports: [errPort],
        });
        swEvents.dispatchEvent(errEvent);
        assert.deepEqual(await errReply.promise, { ok: false, error: 'ipc boom' });
    }
    });

    // Multiple overrideGlobals() calls on the same test context MUST restore globals in strict LIFO order.
    for (const [key, expectedDesc] of preTestDescriptors.entries()) {
        assert.deepEqual(
            Object.getOwnPropertyDescriptor(globalThis, key),
            expectedDesc,
            `globalThis.${key} must match pre-test descriptor after LIFO restoration`,
        );
    }
});
