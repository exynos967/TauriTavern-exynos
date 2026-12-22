import assert from 'node:assert/strict';
import vm from 'node:vm';

import { buildOfflineLibsSource } from '../../src/tauri/main/services/tavern-helper/offline-libs.js';
import { buildTavernHelperPreludeSource } from '../../src/tauri/main/services/tavern-helper/sandbox-prelude.js';
import { TAVERN_SCRIPT_SANDBOX_ATTR } from '../../src/tauri/main/services/tavern-helper/protocol.js';
import { mountTavernHelperSandbox } from '../../src/tauri/main/services/tavern-helper/sandbox-host-controller.js';
import {
    createScopedScriptRuntime,
    makeScriptKey,
} from '../../src/tauri/main/services/tavern-helper/scoped-script-runtime.js';

export const plain = (v) => structuredClone(v);
export const jsonPlain = (v) => JSON.parse(JSON.stringify(v));

export function makeScript(overrides = {}) {
    return {
        id: 'script-1',
        scopeKind: 'character',
        ownerId: 'Alice',
        parentId: null,
        isFolder: false,
        name: 'MVU Tracker',
        enabled: true,
        effectiveEnabled: true,
        content: 'console.log("hello");',
        contentSha256: 'aaaa1111bbbb2222',
        approvedSha256: null,
        info: '',
        buttonEnabled: true,
        buttons: [{ name: 'Sync', visible: true }],
        data: {},
        exportWith: { data: true, button: true },
        displayOrder: 0,
        updatedAtMs: 1,
        ...overrides,
    };
}

function createListenerRegistry() {
    const map = new Map();
    return {
        map,
        add(type, fn) {
            const list = map.get(type) || [];
            list.push(fn);
            map.set(type, list);
        },
        remove(type, fn) {
            const list = map.get(type) || [];
            const idx = list.indexOf(fn);
            if (idx !== -1) list.splice(idx, 1);
        },
        dispatch(type, event) {
            for (const fn of (map.get(type) || []).slice()) {
                fn(event);
            }
        },
    };
}

function createPreludeVmGlobal(listeners, onParentPostMessage) {
    const sg = {
        console,
        setTimeout,
        clearTimeout,
        queueMicrotask,
        Promise,
        URL,
        TextEncoder,
        TextDecoder,
        Math,
        Date,
        JSON,
        Map,
        Set,
        WeakMap,
        Proxy,
        Reflect,
        Object,
        Array,
        Error,
        TypeError,
        RangeError,
        RegExp,
        Number,
        String,
        Boolean,
        Symbol,
        parseInt,
        parseFloat,
        isNaN,
        isFinite,
        encodeURIComponent,
        decodeURIComponent,
        parent: { postMessage: onParentPostMessage },
        addEventListener: (t, f) => listeners.add(t, f),
        removeEventListener: (t, f) => listeners.remove(t, f),
    };
    sg.window = sg;
    sg.globalThis = sg;
    return sg;
}

export function bootPreludeVmFromSrcdoc(srcdoc, { onParentPostMessage } = {}) {
    const cfgMatch = /const CFG = (\{[\s\S]*?\});\n/.exec(srcdoc);
    assert.ok(cfgMatch, 'srcdoc must contain CFG');
    const cfg = JSON.parse(cfgMatch[1]);
    const listeners = createListenerRegistry();
    let readyPacket = null;
    const sandbox = createPreludeVmGlobal(listeners, (msg) => {
        if (msg?.type === 'tt-th:ready') readyPacket = msg;
        onParentPostMessage?.(msg);
    });
    const ctx = vm.createContext(sandbox);
    vm.runInContext(buildOfflineLibsSource(), ctx);
    vm.runInContext(
        buildTavernHelperPreludeSource({
            sessionNonce: cfg.nonce,
            trustTier: cfg.trustTier,
            initialContext: cfg.initialContext,
            initialMirror: cfg.initialMirror,
            scopeContext: cfg.scopeContext,
            iframeName: cfg.iframeName,
            contextEpoch: cfg.contextEpoch,
        }),
        ctx,
    );
    return {
        nonce: cfg.nonce,
        cfg,
        initialMirror: cfg.initialMirror,
        initialContext: cfg.initialContext,
        ctx,
        sandbox,
        getReadyPacket: () => readyPacket,
        attachPort(port) {
            listeners.dispatch('message', { data: { type: 'tt-th:port', nonce: cfg.nonce }, ports: [port] });
        },
    };
}

/** Boots an isolated Prelude VM wired to a mock MessagePort pair with immediate handshake. */
export function createSandboxVm({
    initialContext = {},
    initialMirror = null,
    scopeContext = {},
    rpcHandler = null,
    contextEpoch = 0,
    iframeName = 'floor-0-card',
} = {}) {
    const nonce = 'test-nonce-1234';
    const hostMessages = [];
    const listeners = createListenerRegistry();

    const hostPort = {
        onmessage: null,
        start() {},
        close() {},
        postMessage(msg) {
            queueMicrotask(() => {
                sandboxPort.onmessage?.({ data: structuredClone(msg) });
            });
        },
    };
    const sandboxPort = {
        onmessage: null,
        start() {},
        close() {},
        postMessage(msg) {
            hostMessages.push(msg);
            if (msg.type === 'rpc' && typeof rpcHandler === 'function') {
                Promise.resolve()
                    .then(() => rpcHandler(msg))
                    .then(
                        (result) => hostPort.postMessage({ type: 'rpc_res', id: msg.id, ok: true, result }),
                        (err) => hostPort.postMessage({
                            type: 'rpc_res',
                            id: msg.id,
                            ok: false,
                            error: err?.message || String(err),
                            errorName: err?.name || 'Error',
                            errorCode: err?.code || '',
                        }),
                    );
            }
        },
    };

    const sandbox = createPreludeVmGlobal(listeners, (msg) => {
        if (msg && msg.type === 'tt-th:ready' && msg.nonce === nonce) {
            listeners.dispatch('message', { data: { type: 'tt-th:port', nonce }, ports: [sandboxPort] });
        }
    });
    const ctx = vm.createContext(sandbox);
    vm.runInContext(buildOfflineLibsSource(), ctx);
    vm.runInContext(
        buildTavernHelperPreludeSource({
            sessionNonce: nonce,
            initialContext,
            initialMirror,
            scopeContext,
            iframeName,
            contextEpoch,
        }),
        ctx,
    );

    return { ctx, sandbox, hostPort, hostMessages };
}

/**
 * Installs mocked `window`, `document`, and `MessageChannel` globals for Host Controller tests
 * and unconditionally restores them in `finally`.
 */
export function withMockDomHost(run, options = {}) {
    const {
        onIframePostMessage,
        onHostPortPostMessage,
        createPortPair,
    } = options;
    const prevDoc = globalThis.document;
    const prevWin = globalThis.window;
    const prevMC = globalThis.MessageChannel;
    const winListeners = createListenerRegistry();
    const postedToSandbox = [];
    const hostPorts = [];
    const iframes = [];

    globalThis.window = /** @type {any} */ ({
        addEventListener: (type, fn) => winListeners.add(type, fn),
        removeEventListener: (type, fn) => winListeners.remove(type, fn),
    });
    globalThis.document = /** @type {any} */ ({
        createElement() {
            const attrs = {};
            const frame = {
                style: {},
                attrs,
                srcdoc: '',
                contentWindow: {
                    postMessage(msg, origin, transfer) {
                        postedToSandbox.push(msg);
                        onIframePostMessage?.(msg, origin, transfer, frame);
                    },
                },
                setAttribute(k, v) { attrs[k] = v; },
                removeAttribute(k) { delete attrs[k]; },
                remove() {},
            };
            iframes.push(frame);
            return frame;
        },
    });
    globalThis.MessageChannel = /** @type {any} */ (class {
        constructor() {
            if (typeof createPortPair === 'function') {
                const { port1, port2 } = createPortPair();
                this.port1 = port1;
                this.port2 = port2;
                hostPorts.push(port1);
                return;
            }
            const sent = [];
            this.port1 = {
                onmessage: null,
                start() {},
                close() {},
                sent,
                postMessage(msg) {
                    if (typeof onHostPortPostMessage === 'function') {
                        onHostPortPostMessage(msg, sent);
                    }
                    sent.push(msg);
                    postedToSandbox.push(msg);
                },
            };
            this.port2 = { onmessage: null, start() {}, close() {}, postMessage() {} };
            hostPorts.push(this.port1);
        }
    });

    const completeHandshake = (iframe, readyPayload) => {
        const match = /"nonce":"([^"]+)"/.exec(iframe.srcdoc);
        assert.ok(match, 'iframe srcdoc must contain nonce');
        const data = readyPayload ?? { type: 'tt-th:ready', nonce: match[1] };
        winListeners.dispatch('message', { source: iframe.contentWindow, data });
        return hostPorts[hostPorts.length - 1];
    };
    const container = /** @type {any} */ ({ append() {}, prepend() {} });

    return Promise.resolve()
        .then(() => run({
            container,
            iframes,
            hostPorts,
            postedToSandbox,
            winListeners: winListeners.map,
            completeHandshake,
        }))
        .finally(() => {
            globalThis.document = prevDoc;
            globalThis.window = prevWin;
            globalThis.MessageChannel = prevMC;
        });
}

/** Wires a real Host Controller directly to a real Prelude VM via live bidirectional MessageChannel. */
export async function withWiredControllerAndPrelude(mountOpts, fn) {
    const sentToVm = [];
    const sentToHost = [];
    const rpcResults = [];
    let bootedVm = null;

    await withMockDomHost(
        async ({ container, completeHandshake }) => {
            const handle = mountTavernHelperSandbox({
                container,
                html: '<div></div>',
                headless: true,
                ...mountOpts,
            });
            bootedVm = bootPreludeVmFromSrcdoc(handle.iframe.srcdoc);
            const complete = () => {
                const readyPacket = bootedVm.getReadyPacket();
                assert.ok(readyPacket && readyPacket.type === 'tt-th:ready');
                completeHandshake(handle.iframe, readyPacket);
            };
            const flush = () => new Promise((r) => setTimeout(r, 20));
            try {
                await fn({
                    handle,
                    sandbox: bootedVm.sandbox,
                    completeHandshake: complete,
                    sentToVm,
                    sentToHost,
                    rpcResults,
                    flush,
                });
            } finally {
                handle.dispose();
            }
        },
        {
            onIframePostMessage(data, _origin, transfer) {
                if (data?.type === 'tt-th:port' && transfer?.[0]) {
                    bootedVm?.attachPort(transfer[0]);
                }
            },
            createPortPair() {
                const port1 = {
                    onmessage: null,
                    start() {},
                    close() {},
                    postMessage(m) {
                        const copy = structuredClone(m);
                        sentToVm.push(copy);
                        if (copy.type === 'rpc_res') rpcResults.push(copy);
                        queueMicrotask(() => port2.onmessage?.({ data: structuredClone(copy) }));
                    },
                };
                const port2 = {
                    onmessage: null,
                    start() {},
                    close() {},
                    postMessage(m) {
                        const copy = structuredClone(m);
                        sentToHost.push(copy);
                        queueMicrotask(() => port1.onmessage?.({ data: structuredClone(copy) }));
                    },
                };
                return { port1, port2 };
            },
        },
    );
}

/** Wires a real ScopedScriptRuntime + real Host Controller + live Prelude VMs per mounted script. */
export async function withLiveScopedRuntimeHarness(store, fn, extraBridge = {}) {
    const mountedVms = new Map();
    const sentByScript = new Map();
    const disposedScripts = [];
    const savedChats = [];
    const flush = () => new Promise((r) => setTimeout(r, 12));
    let activeScriptKey = '';

    await withMockDomHost(
        async ({ container, completeHandshake }) => {
            const bridge = /** @type {any} */ ({
                async listScopeScripts(scope, ownerId) {
                    return (store[`${scope}:${ownerId}`] || []).map((s) => ({ ...s }));
                },
                emitEvent() {},
                ...extraBridge,
            });

            const runtime = createScopedScriptRuntime({
                container,
                bridge,
                mountSandbox(opts) {
                    const key = makeScriptKey(
                        opts.context.scriptScopeKind,
                        opts.context.scriptOwnerId,
                        opts.context.scriptId,
                    );
                    activeScriptKey = key;
                    const h = mountTavernHelperSandbox({
                        ...opts,
                        // These tests exercise the isolated thin Context and its saveChat RPC.
                        trustTier: 'isolated', sandboxAttr: TAVERN_SCRIPT_SANDBOX_ATTR,
                        onSaveChat: async (ctx) => { savedChats.push(ctx.stableChatId); },
                    });
                    const origDispose = h.dispose;
                    h.dispose = () => {
                        disposedScripts.push(key);
                        origDispose();
                    };
                    const booted = bootPreludeVmFromSrcdoc(h.iframe.srcdoc);
                    const entry = { scriptKey: key, ...booted };
                    mountedVms.set(key, entry);
                    completeHandshake(h.iframe, { type: 'tt-th:ready', nonce: entry.nonce });
                    return /** @type {any} */ (h);
                },
            });

            try {
                await fn({
                    runtime,
                    bridge,
                    mountedVms,
                    sentByScript,
                    disposedScripts,
                    savedChats,
                    flush,
                });
            } finally {
                runtime.dispose();
            }
        },
        {
            onIframePostMessage(data, _origin, transfer) {
                if (data?.type === 'tt-th:port' && transfer?.[0]) {
                    for (const entry of mountedVms.values()) {
                        if (entry.nonce === data.nonce) entry.attachPort(transfer[0]);
                    }
                }
            },
            createPortPair() {
                const sent = [];
                const port2 = {
                    onmessage: null,
                    start() {},
                    close() {},
                    postMessage(m) {
                        queueMicrotask(() => port1.onmessage?.({ data: structuredClone(m) }));
                    },
                };
                const port1 = {
                    onmessage: null,
                    start() {},
                    close() {},
                    sent,
                    postMessage(m) {
                        sent.push(structuredClone(m));
                        queueMicrotask(() => port2.onmessage?.({ data: structuredClone(m) }));
                    },
                };
                sentByScript.set(activeScriptKey, sent);
                return { port1, port2 };
            },
        },
    );
}
