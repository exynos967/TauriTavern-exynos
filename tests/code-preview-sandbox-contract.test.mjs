import test from 'node:test';
import assert from 'node:assert/strict';

import {
    CODE_PREVIEW_HEIGHT_MESSAGE_TYPE,
    CODE_PREVIEW_ISOLATED_SANDBOX_ATTR,
    CODE_PREVIEW_TRUSTED_SANDBOX_ATTR,
    buildCodePreviewSrcdoc,
    mountSandboxDocument,
} from '../src/tauri/main/services/code-preview/code-preview-document.js';
import { mountCodePreviewSandbox } from '../src/tauri/main/services/code-preview/code-preview-sandbox.js';

function createMockIframe({ throwOnSrcSet = false, trackSrcdocAssignments = false } = {}) {
    const attrs = {};
    const removedAttrs = [];
    let srcdocVal = '';
    let srcdocAssignments = 0;

    const iframe = /** @type {any} */ ({
        attrs,
        removedAttrs,
        get srcdocAssignments() {
            return srcdocAssignments;
        },
        setAttribute(k, v) {
            attrs[k] = v;
        },
        removeAttribute(k) {
            removedAttrs.push(k);
            delete attrs[k];
        },
    });

    if (trackSrcdocAssignments) {
        Object.defineProperty(iframe, 'srcdoc', {
            configurable: true,
            enumerable: true,
            get: () => srcdocVal,
            set: (v) => {
                srcdocAssignments += 1;
                srcdocVal = v;
            },
        });
    } else {
        iframe.srcdoc = '';
    }

    if (throwOnSrcSet) {
        Object.defineProperty(iframe, 'src', {
            configurable: true,
            enumerable: true,
            get: () => undefined,
            set: () => {
                throw new Error('iframe.src assignment rejected');
            },
        });
    }

    return iframe;
}

async function withMockWindow(run) {
    const prevWin = globalThis.window;
    globalThis.window = /** @type {any} */ ({});
    try {
        return await run();
    } finally {
        if (prevWin === undefined) delete globalThis.window;
        else globalThis.window = prevWin;
    }
}

test('code preview sandbox attributes forbid allow-same-origin in isolated mode and buildCodePreviewSrcdoc injects prelude before user scripts', () => {
    assert.ok(CODE_PREVIEW_ISOLATED_SANDBOX_ATTR.includes('allow-scripts'));
    assert.ok(!/\ballow-same-origin\b/i.test(CODE_PREVIEW_ISOLATED_SANDBOX_ATTR));
    assert.ok(CODE_PREVIEW_TRUSTED_SANDBOX_ATTR.includes('allow-scripts'));
    assert.ok(/\ballow-same-origin\b/i.test(CODE_PREVIEW_TRUSTED_SANDBOX_ATTR));

    const srcdoc = buildCodePreviewSrcdoc({
        html: '<div id="hud">hi</div><script>boot()</script>',
        sessionNonce: 'abc123',
        trustTier: 'isolated',
    });
    assert.ok(srcdoc.startsWith('<!DOCTYPE html>\n'));
    const preludeIdx = srcdoc.indexOf('id="tt-code-preview-prelude"');
    const userScriptIdx = srcdoc.indexOf('<script>boot()</script>');
    assert.ok(preludeIdx > -1 && userScriptIdx > preludeIdx);
    assert.equal(srcdoc.includes('<base '), false);
});

test('tt-sandbox protocol mounts via convertFileSrc, revokes on early dispose race, revokes on normal dispose, and uses srcdoc outside Tauri', async () => {
    // 1. Normal tt-sandbox mount -> iframe.src = tt-sandbox URL (srcdoc stays empty) -> clearDocument() clears src & revokes token once.
    await withMockWindow(async () => {
        const registered = [];
        const revoked = [];
        let disposed = false;

        globalThis.window.isTauri = true;
        globalThis.window.__TAURI_INTERNALS__ = {
            invoke: async (command, args) => {
                if (command === 'register_sandbox_document') {
                    registered.push(args.html);
                    return 'sandbox-token-001';
                }
                if (command === 'revoke_sandbox_document') {
                    revoked.push(args.token);
                    return null;
                }
                throw new Error(`Unexpected command: ${command}`);
            },
            convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
        };

        const iframe = createMockIframe();
        const html = buildCodePreviewSrcdoc({
            html: '<div id="hello">tt-sandbox</div>',
            sessionNonce: 'n-normal',
            trustTier: 'isolated',
        });
        const doc = mountSandboxDocument(iframe, html, {
            trustTier: 'isolated',
            isDisposed: () => disposed,
            reportError: () => {},
        });

        await new Promise((r) => setTimeout(r, 15));
        assert.equal(registered.length, 1);
        assert.ok(registered[0].includes('tt-sandbox'));
        assert.equal(iframe.src, 'tt-sandbox://localhost/sandbox-token-001');
        assert.equal(iframe.srcdoc, '');

        disposed = true;
        doc.clearDocument();
        await new Promise((r) => setTimeout(r, 15));
        assert.equal(iframe.src, 'about:blank');
        assert.ok(iframe.removedAttrs.includes('src'));
        assert.ok(iframe.removedAttrs.includes('srcdoc'));
        assert.deepEqual(revoked, ['sandbox-token-001']);

        // Idempotent second clear does not double-revoke.
        doc.clearDocument();
        await new Promise((r) => setTimeout(r, 10));
        assert.deepEqual(revoked, ['sandbox-token-001']);
    });

    // 2. Early dispose BEFORE register_sandbox_document resolves -> NEVER assigns iframe.src and immediately revokes token!
    await withMockWindow(async () => {
        const gate = Promise.withResolvers();
        const revoked = [];
        let disposed = false;

        globalThis.window.isTauri = true;
        globalThis.window.__TAURI_INTERNALS__ = {
            invoke: async (command, args) => {
                if (command === 'register_sandbox_document') {
                    return gate.promise;
                }
                if (command === 'revoke_sandbox_document') {
                    revoked.push(args.token);
                    return null;
                }
                throw new Error(`Unexpected command: ${command}`);
            },
            convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
        };

        const iframe = createMockIframe();
        const doc = mountSandboxDocument(iframe, '<div>early-dispose</div>', {
            trustTier: 'isolated',
            isDisposed: () => disposed,
            reportError: () => {},
        });

        disposed = true;
        doc.clearDocument();
        gate.resolve('sandbox-token-early');
        await new Promise((r) => setTimeout(r, 15));

        assert.equal(iframe.src, undefined, 'early-disposed iframe must NEVER receive iframe.src');
        assert.deepEqual(revoked, ['sandbox-token-early'], 'early-disposed token must be revoked immediately on resolve');
    });

    // 3. Non-Tauri environment (window.isTauri !== true) assigns iframe.srcdoc directly.
    await withMockWindow(async () => {
        let disposed = false;
        const iframe = createMockIframe();
        const doc = mountSandboxDocument(iframe, '<div id="non-tauri-doc">non-tauri</div>', {
            trustTier: 'isolated',
            isDisposed: () => disposed,
            reportError: () => {},
        });
        assert.equal(iframe.src, undefined);
        assert.ok(iframe.srcdoc.includes('non-tauri-doc'));

        disposed = true;
        doc.clearDocument();
        assert.equal(iframe.srcdoc, '');
        assert.ok(iframe.removedAttrs.includes('srcdoc'));
    });

    // 4. Trusted tier assigns iframe.srcdoc directly even in real Tauri mode without registering tt-sandbox.
    await withMockWindow(async () => {
        let invokeCalls = 0;
        let disposed = false;
        globalThis.window.isTauri = true;
        globalThis.window.__TAURI_INTERNALS__ = {
            invoke: async () => {
                invokeCalls += 1;
                return 'unused';
            },
            convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
        };

        const iframe = createMockIframe();
        const doc = mountSandboxDocument(iframe, '<div id="trusted-doc">trusted</div>', {
            trustTier: 'trusted',
            isDisposed: () => disposed,
            reportError: () => {},
        });
        assert.equal(invokeCalls, 0);
        assert.ok(iframe.srcdoc.includes('trusted-doc'));

        disposed = true;
        doc.clearDocument();
        assert.equal(iframe.src, 'about:blank');
        assert.ok(iframe.removedAttrs.includes('srcdoc'));
    });
});

test('real Tauri mode fails closed on register_sandbox_document / convertFileSrc errors without EVER assigning iframe.srcdoc', async () => {
    const unhandledRejections = [];
    const onUnhandled = (reason) => unhandledRejections.push(reason);
    process.on('unhandledRejection', onUnhandled);

    const runFailureCase = async ({
        label,
        internalsOverride,
        invokeImpl,
        convertFileSrcImpl,
        throwOnSrcSet = false,
        expectedRevoked = [],
    }) => {
        await withMockWindow(async () => {
            const revoked = [];
            const mountFailures = [];
            const reported = [];
            let disposed = false;

            globalThis.window.isTauri = true;
            if (internalsOverride !== undefined) {
                globalThis.window.__TAURI_INTERNALS__ = internalsOverride;
            } else {
                globalThis.window.__TAURI_INTERNALS__ = {
                    invoke: (command, args) => {
                        if (command === 'revoke_sandbox_document') {
                            revoked.push(args.token);
                            return Promise.resolve(null);
                        }
                        return invokeImpl(command, args);
                    },
                    convertFileSrc: convertFileSrcImpl ?? ((filePath, protocol) => `${protocol}://localhost/${filePath}`),
                };
            }

            const iframe = createMockIframe({ throwOnSrcSet, trackSrcdocAssignments: true });
            const doc = mountSandboxDocument(iframe, `<div id="fail-case">${label}</div>`, {
                trustTier: 'isolated',
                isDisposed: () => disposed,
                reportError: (ctx, err) => reported.push({ ctx, err }),
                onMountFailure: (err, operation) => mountFailures.push({ err, operation }),
            });

            await new Promise((r) => setTimeout(r, 20));
            assert.equal(iframe.srcdocAssignments, 0, `${label}: iframe.srcdoc MUST NEVER be assigned in real Tauri mode`);
            assert.equal(iframe.srcdoc, '', `${label}: iframe.srcdoc must remain empty`);
            assert.equal(iframe.src, undefined, `${label}: iframe.src must remain unassigned`);
            assert.equal(mountFailures.length, 1, `${label}: onMountFailure must be called once`);
            assert.ok(mountFailures[0].err instanceof Error, `${label}: onMountFailure must receive an Error`);
            assert.ok(reported.length >= 1, `${label}: reportError must capture the failure`);
            assert.deepEqual(revoked, expectedRevoked, `${label}: obtained token must be revoked on downstream failure`);

            disposed = true;
            doc.clearDocument();
            assert.equal(iframe.srcdocAssignments, 0, `${label}: clearDocument must still never assign iframe.srcdoc`);
        });
    };

    try {
        await runFailureCase({
            label: 'async-reject',
            invokeImpl: async () => { throw new Error('register IPC rejected'); },
        });
        await runFailureCase({
            label: 'sync-throw',
            invokeImpl: () => { throw new Error('register IPC sync throw'); },
        });
        await runFailureCase({
            label: 'empty-token',
            invokeImpl: async () => '',
        });
        await runFailureCase({
            label: 'null-token',
            invokeImpl: async () => null,
        });
        await runFailureCase({
            label: 'convertFileSrc-throw',
            invokeImpl: async () => 'tok-convert-throw',
            convertFileSrcImpl: () => { throw new Error('convertFileSrc boom'); },
            expectedRevoked: ['tok-convert-throw'],
        });
        await runFailureCase({
            label: 'convertFileSrc-empty-url',
            invokeImpl: async () => 'tok-empty-url',
            convertFileSrcImpl: () => '   ',
            expectedRevoked: ['tok-empty-url'],
        });
        await runFailureCase({
            label: 'missing-tauri-internals',
            internalsOverride: null,
        });
        await runFailureCase({
            label: 'missing-invoke-capability',
            internalsOverride: {
                convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
            },
        });
        await runFailureCase({
            label: 'missing-convertFileSrc-capability',
            internalsOverride: {
                invoke: async () => 'tok-unused',
            },
        });
        await runFailureCase({
            label: 'iframe-src-setter-throw',
            invokeImpl: async () => 'tok-src-setter-throw',
            throwOnSrcSet: true,
            expectedRevoked: ['tok-src-setter-throw'],
        });

        await new Promise((r) => setTimeout(r, 20));
        assert.deepEqual(unhandledRejections, []);
    } finally {
        process.off('unhandledRejection', onUnhandled);
    }
});

test('failed revoke_sandbox_document stays pending and retries cleanly until IPC recovers', async () => {
    const unhandledRejections = [];
    const onUnhandled = (reason) => unhandledRejections.push(reason);
    process.on('unhandledRejection', onUnhandled);

    try {
        // 1. Async revoke failure after releaseDocument() retries via retryPendingRevokes() without double-revoking once succeeded.
        await withMockWindow(async () => {
            let failRevoke = true;
            let revokeAttempts = 0;
            let disposed = false;
            const reported = [];

            globalThis.window.isTauri = true;
            globalThis.window.__TAURI_INTERNALS__ = {
                invoke: async (command) => {
                    if (command === 'register_sandbox_document') return 'tok-retry-revoke';
                    if (command === 'revoke_sandbox_document') {
                        revokeAttempts += 1;
                        if (failRevoke) {
                            throw new Error(`revoke attempt #${revokeAttempts} failed`);
                        }
                        return null;
                    }
                    throw new Error(`Unexpected command: ${command}`);
                },
                convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
            };

            const iframe = createMockIframe();
            const doc = mountSandboxDocument(iframe, '<div>retry-revoke</div>', {
                trustTier: 'isolated',
                isDisposed: () => disposed,
                reportError: (ctx, err) => reported.push({ ctx, err }),
            });

            await new Promise((r) => setTimeout(r, 15));
            assert.equal(iframe.src, 'tt-sandbox://localhost/tok-retry-revoke');

            doc.releaseDocument();
            await new Promise((r) => setTimeout(r, 15));
            assert.equal(revokeAttempts, 1);
            assert.equal(doc.hasPendingRevoke(), true);

            // Retry #1 while still failing
            assert.equal(await doc.retryPendingRevokes(), false);
            assert.equal(revokeAttempts, 2);
            assert.equal(doc.hasPendingRevoke(), true);

            // Retry #2 after IPC recovers
            failRevoke = false;
            assert.equal(await doc.retryPendingRevokes(), true);
            assert.equal(revokeAttempts, 3);
            assert.equal(doc.hasPendingRevoke(), false);

            // Subsequent retry & clearDocument are no-ops for revoke
            disposed = true;
            doc.clearDocument();
            assert.equal(await doc.retryPendingRevokes(), true);
            assert.equal(revokeAttempts, 3);
            assert.equal(reported.filter((r) => r.ctx === 'revokeSandboxDocument').length, 2);
        });

        // 2. Late registration resolving AFTER clearDocument() whose first revoke throws synchronously retries cleanly.
        await withMockWindow(async () => {
            const gate = Promise.withResolvers();
            let failLateRevoke = true;
            let lateRevokeAttempts = 0;
            let disposed = false;

            globalThis.window.isTauri = true;
            globalThis.window.__TAURI_INTERNALS__ = {
                invoke: (command) => {
                    if (command === 'register_sandbox_document') return gate.promise;
                    if (command === 'revoke_sandbox_document') {
                        lateRevokeAttempts += 1;
                        if (failLateRevoke) throw new Error('sync revoke throw');
                        return Promise.resolve(null);
                    }
                    throw new Error(`Unexpected command: ${command}`);
                },
                convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
            };

            const iframe = createMockIframe();
            const doc = mountSandboxDocument(iframe, '<div>late-revoke-retry</div>', {
                trustTier: 'isolated',
                isDisposed: () => disposed,
                reportError: () => {},
            });

            disposed = true;
            doc.clearDocument();
            gate.resolve('tok-late-retry');
            await new Promise((r) => setTimeout(r, 15));

            assert.equal(lateRevokeAttempts, 1);
            assert.equal(iframe.src, undefined);
            assert.equal(doc.hasPendingRevoke(), true);

            failLateRevoke = false;
            assert.equal(await doc.retryPendingRevokes(), true);
            assert.equal(lateRevokeAttempts, 2);
            assert.equal(doc.hasPendingRevoke(), false);

            assert.equal(await doc.retryPendingRevokes(), true);
            assert.equal(lateRevokeAttempts, 2);
        });

        await new Promise((r) => setTimeout(r, 20));
        assert.deepEqual(unhandledRejections, []);
    } finally {
        process.off('unhandledRejection', onUnhandled);
    }
});

// ============================================================================
// mountCodePreviewSandbox contract tests
// ============================================================================

function createSandboxTestEnv({
    onRemoveListener,
    onIframeRemove,
    onRemoveAttribute,
} = {}) {
    const listeners = new Map();
    let addListenerCalls = 0;
    let removeListenerCalls = 0;
    let iframeRemoveCalls = 0;
    let clearAttrCalls = 0;

    const fakeWindow = {
        addEventListener(type, fn) {
            addListenerCalls += 1;
            if (!listeners.has(type)) listeners.set(type, new Set());
            listeners.get(type).add(fn);
        },
        removeEventListener(type, fn) {
            removeListenerCalls += 1;
            onRemoveListener?.(type, fn, removeListenerCalls);
            listeners.get(type)?.delete(fn);
        },
        dispatchMessage(event) {
            for (const fn of Array.from(listeners.get('message') ?? [])) {
                fn(event);
            }
        },
    };

    const createdIframes = [];
    const fakeDocument = {
        defaultView: { getComputedStyle: () => [] },
        documentElement: {},
        createElement(tag) {
            assert.equal(tag, 'iframe');
            const attrs = {};
            const iframe = {
                tagName: 'IFRAME',
                attrs,
                className: '',
                referrerPolicy: '',
                title: '',
                style: { cssText: '', height: '' },
                contentWindow: { id: `cw-${createdIframes.length}` },
                parentNode: null,
                srcdoc: '',
                setAttribute(k, v) {
                    attrs[k] = String(v);
                },
                getAttribute(k) {
                    return Object.hasOwn(attrs, k) ? attrs[k] : null;
                },
                removeAttribute(k) {
                    clearAttrCalls += 1;
                    onRemoveAttribute?.(k, clearAttrCalls);
                    delete attrs[k];
                },
                remove() {
                    iframeRemoveCalls += 1;
                    onIframeRemove?.(iframeRemoveCalls);
                    if (this.parentNode) {
                        const idx = this.parentNode.children.indexOf(this);
                        if (idx !== -1) this.parentNode.children.splice(idx, 1);
                        this.parentNode = null;
                    }
                },
            };
            createdIframes.push(iframe);
            return iframe;
        },
    };

    const container = {
        ownerDocument: fakeDocument,
        children: [],
        append(node) {
            node.parentNode = container;
            this.children.push(node);
        },
    };

    return {
        fakeWindow,
        fakeDocument,
        container,
        createdIframes,
        get listenerCount() {
            return listeners.get('message')?.size ?? 0;
        },
        get addListenerCalls() {
            return addListenerCalls;
        },
        get removeListenerCalls() {
            return removeListenerCalls;
        },
        get iframeRemoveCalls() {
            return iframeRemoveCalls;
        },
        get clearAttrCalls() {
            return clearAttrCalls;
        },
    };
}

async function withSandboxWindow(env, run) {
    const prevWin = globalThis.window;
    globalThis.window = /** @type {any} */ (env.fakeWindow);
    try {
        return await run();
    } finally {
        if (prevWin === undefined) delete globalThis.window;
        else globalThis.window = prevWin;
    }
}

function extractSessionNonce(srcdoc) {
    const match = /const NONCE = "([^"]+)";/.exec(String(srcdoc ?? ''));
    assert.ok(match, 'expected NONCE in generated srcdoc');
    return match[1];
}

async function flushMicrotasks(turns = 6) {
    for (let i = 0; i < turns; i += 1) {
        await Promise.resolve();
    }
}

test('mountCodePreviewSandbox enforces trustTier and sandboxAttr invariants before attaching listeners or mutating DOM', async () => {
    const env = createSandboxTestEnv();

    await withSandboxWindow(env, () => {
        // Invalid trustTier values throw immediately
        for (const badTier of ['untrusted', '', null, 123, 'ISOLATED', 'TRUSTED']) {
            assert.throws(
                () => mountCodePreviewSandbox({ container: env.container, html: '<p>x</p>', trustTier: /** @type {any} */ (badTier) }),
                /Invalid code preview trust tier/,
                `bad trustTier=${String(badTier)}`,
            );
        }

        // Isolated rejects any sandboxAttr containing allow-same-origin (case-insensitive) or non-string
        for (const badIsolatedAttr of [
            'allow-scripts allow-same-origin',
            'allow-scripts ALLOW-SAME-ORIGIN',
            'Allow-Same-Origin',
            123,
            {},
        ]) {
            assert.throws(
                () => mountCodePreviewSandbox({
                    container: env.container,
                    html: '<p>x</p>',
                    trustTier: 'isolated',
                    sandboxAttr: /** @type {any} */ (badIsolatedAttr),
                }),
                /Incompatible code preview sandbox permissions/,
                `bad isolated sandboxAttr=${String(badIsolatedAttr)}`,
            );
        }

        // Trusted rejects custom sandboxAttr diverging from CODE_PREVIEW_TRUSTED_SANDBOX_ATTR or non-string
        for (const badTrustedAttr of [
            'allow-scripts',
            'allow-scripts allow-same-origin',
            `${CODE_PREVIEW_TRUSTED_SANDBOX_ATTR} allow-top-navigation`,
            123,
        ]) {
            assert.throws(
                () => mountCodePreviewSandbox({
                    container: env.container,
                    html: '<p>x</p>',
                    trustTier: 'trusted',
                    sandboxAttr: /** @type {any} */ (badTrustedAttr),
                }),
                /Incompatible code preview sandbox permissions/,
                `bad trusted sandboxAttr=${String(badTrustedAttr)}`,
            );
        }

        assert.equal(env.createdIframes.length, 0, 'validation failures must not create iframe');
        assert.equal(env.addListenerCalls, 0, 'validation failures must not attach message listener');
        assert.equal(env.container.children.length, 0);

        // Valid isolated custom attr & invalid minHeight falls back to 220px
        const isolatedHandle = mountCodePreviewSandbox({
            container: env.container,
            html: '<p>safe</p>',
            trustTier: 'isolated',
            sandboxAttr: 'allow-scripts',
            minHeight: -5,
        });
        assert.equal(isolatedHandle.iframe.getAttribute('sandbox'), 'allow-scripts');
        assert.equal(isolatedHandle.iframe.referrerPolicy, 'no-referrer');
        assert.ok(isolatedHandle.iframe.style.cssText.includes('height:220px;'));
        isolatedHandle.dispose();

        // Valid trusted tier with exact CODE_PREVIEW_TRUSTED_SANDBOX_ATTR succeeds
        const trustedHandle = mountCodePreviewSandbox({
            container: env.container,
            html: '<p>trusted</p>',
            trustTier: 'trusted',
            sandboxAttr: CODE_PREVIEW_TRUSTED_SANDBOX_ATTR,
        });
        assert.equal(trustedHandle.iframe.getAttribute('sandbox'), CODE_PREVIEW_TRUSTED_SANDBOX_ATTR);
        trustedHandle.dispose();
    });
});

test('mountCodePreviewSandbox message listener validates source, sessionNonce, type, height, lifecycle, and isolates onHeightChange errors', async () => {
    const env = createSandboxTestEnv();

    await withSandboxWindow(env, () => {
        const heights = [];
        const reported = [];
        let throwOnHeight = false;

        const handle = mountCodePreviewSandbox({
            container: env.container,
            html: '<p>body</p>',
            trustTier: 'isolated',
            minHeight: 150,
            onHeightChange: (h) => {
                heights.push(h);
                if (throwOnHeight) throw new Error('callback exploded');
            },
            reportError: (ctx, err) => reported.push({ ctx, err }),
        });

        const nonce = extractSessionNonce(handle.iframe.srcdoc);
        const validSource = handle.iframe.contentWindow;
        const spoofedSource = { id: 'attacker-window' };

        // Rejected messages: wrong source, wrong/missing nonce, wrong type, non-object data, non-positive/non-finite heights
        const rejectedEvents = [
            { source: spoofedSource, data: { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce, height: 400 } },
            { source: null, data: { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce, height: 400 } },
            { source: env.fakeWindow, data: { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce, height: 400 } },
            { source: validSource, data: null },
            { source: validSource, data: 'string-data' },
            { source: validSource, data: { type: 'other_type', nonce, height: 400 } },
            { source: validSource, data: { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce: 'wrong-nonce', height: 400 } },
            { source: validSource, data: { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, height: 400 } },
            { source: validSource, data: { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce, height: 0 } },
            { source: validSource, data: { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce, height: -20 } },
            { source: validSource, data: { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce, height: Number.NaN } },
            { source: validSource, data: { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce, height: Number.POSITIVE_INFINITY } },
            { source: validSource, data: { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce, height: 'abc' } },
        ];
        for (const ev of rejectedEvents) {
            env.fakeWindow.dispatchMessage(ev);
        }
        assert.deepEqual(heights, []);
        assert.equal(handle.iframe.style.height, '');

        // Valid height below minHeight clamps to minHeight (150); fractional height ceils
        env.fakeWindow.dispatchMessage({ source: validSource, data: { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce, height: 80 } });
        assert.equal(handle.iframe.style.height, '150px');
        assert.deepEqual(heights, [150]);

        env.fakeWindow.dispatchMessage({ source: validSource, data: { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce, height: 301.2 } });
        assert.equal(handle.iframe.style.height, '302px');
        assert.deepEqual(heights, [150, 302]);

        // Exception inside onHeightChange is isolated and reported via reportError
        throwOnHeight = true;
        env.fakeWindow.dispatchMessage({ source: validSource, data: { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce, height: 410 } });
        assert.equal(handle.iframe.style.height, '410px');
        assert.equal(reported.length, 1);
        assert.equal(reported[0].ctx, 'onHeightChange');
        assert.match(String(reported[0].err), /callback exploded/);

        // Messages after dispose() are ignored and listener is detached
        handle.dispose();
        assert.equal(env.listenerCount, 0);
        env.fakeWindow.dispatchMessage({ source: validSource, data: { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce, height: 999 } });
        assert.equal(handle.iframe.style.height, '410px');
        assert.deepEqual(heights, [150, 302, 410]);
    });
});

test('mountCodePreviewSandbox fails closed on sync and async mount failure, detaches listener, removes/skips iframe, and calls onMountFailed at most once', async () => {
    // 1. Synchronous mount failure (missing convertFileSrc in real Tauri mode)
    const syncEnv = createSandboxTestEnv();
    await withSandboxWindow(syncEnv, () => {
        const failedErrors = [];
        const reported = [];
        syncEnv.fakeWindow.isTauri = true;
        syncEnv.fakeWindow.__TAURI_INTERNALS__ = { invoke: async () => 'unused' };

        const handle = mountCodePreviewSandbox({
            container: syncEnv.container,
            html: '<p>sync-fail</p>',
            trustTier: 'isolated',
            onMountFailed: (err) => {
                failedErrors.push(err);
                throw new Error('onMountFailed callback error');
            },
            reportError: (ctx, err) => reported.push({ ctx, err }),
        });

        assert.equal(syncEnv.container.children.length, 0, 'sync mount failure must never append iframe');
        assert.equal(syncEnv.listenerCount, 0, 'sync mount failure must detach message listener');
        assert.equal(failedErrors.length, 1);
        assert.ok(reported.some((entry) => entry.ctx === 'onMountFailed'));
        handle.dispose();
    });

    // 2. Asynchronous mount failure (convertFileSrc throws after token registration)
    const asyncEnv = createSandboxTestEnv();
    await withSandboxWindow(asyncEnv, async () => {
        const gate = Promise.withResolvers();
        const revoked = [];
        const failedErrors = [];
        const heights = [];
        let registeredHtml = '';

        asyncEnv.fakeWindow.isTauri = true;
        asyncEnv.fakeWindow.__TAURI_INTERNALS__ = {
            invoke: (command, args) => {
                if (command === 'register_sandbox_document') {
                    registeredHtml = args.html;
                    return gate.promise;
                }
                if (command === 'revoke_sandbox_document') {
                    revoked.push(args.token);
                    return Promise.resolve(null);
                }
                throw new Error(`Unexpected command: ${command}`);
            },
            convertFileSrc: () => {
                throw new Error('convertFileSrc boom');
            },
        };

        const handle = mountCodePreviewSandbox({
            container: asyncEnv.container,
            html: '<p>async-fail</p>',
            trustTier: 'isolated',
            onHeightChange: (h) => heights.push(h),
            onMountFailed: (err) => failedErrors.push(err),
            reportError: () => {},
        });

        assert.equal(asyncEnv.container.children.length, 1, 'iframe appended while registration pending');
        assert.equal(asyncEnv.listenerCount, 1);

        gate.resolve('tok-async-fail');
        await flushMicrotasks();

        assert.equal(asyncEnv.container.children.length, 0, 'async failure must remove mounted iframe');
        assert.equal(asyncEnv.listenerCount, 0, 'async failure must detach message listener');
        assert.deepEqual(revoked, ['tok-async-fail'], 'async failure must revoke registered token via abortMount');
        assert.equal(failedErrors.length, 1);
        assert.match(failedErrors[0].message, /convertFileSrc boom/);

        // Replayed height message with real nonce after failure must be ignored
        const nonce = extractSessionNonce(registeredHtml);
        asyncEnv.fakeWindow.dispatchMessage({
            source: handle.iframe.contentWindow,
            data: { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce, height: 500 },
        });
        assert.deepEqual(heights, []);
    });

    // 3. Early dispose before async rejection suppresses onMountFailed
    const earlyEnv = createSandboxTestEnv();
    await withSandboxWindow(earlyEnv, async () => {
        const gate = Promise.withResolvers();
        const failedErrors = [];
        earlyEnv.fakeWindow.isTauri = true;
        earlyEnv.fakeWindow.__TAURI_INTERNALS__ = {
            invoke: (command) => {
                if (command === 'register_sandbox_document') return gate.promise;
                return Promise.resolve(null);
            },
            convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
        };

        const handle = mountCodePreviewSandbox({
            container: earlyEnv.container,
            html: '<p>early-dispose</p>',
            trustTier: 'isolated',
            onMountFailed: (err) => failedErrors.push(err),
            reportError: () => {},
        });

        handle.dispose();
        gate.reject(new Error('late rejection after dispose'));
        await flushMicrotasks();
        assert.equal(failedErrors.length, 0, 'disposed sandbox must not invoke onMountFailed');
    });
});

test('mountCodePreviewSandbox dispose() enforces doneSteps idempotency, single vs AggregateError rethrow, and finally pending-revoke retry', async () => {
    // 1. Single error rethrown directly; doneSteps skips already-completed steps on retry
    let failRemoveIframe = true;
    const singleErr = new Error('remove iframe failed');
    const singleEnv = createSandboxTestEnv({
        onIframeRemove: () => {
            if (failRemoveIframe) throw singleErr;
        },
    });

    await withSandboxWindow(singleEnv, () => {
        const reported = [];
        const handle = mountCodePreviewSandbox({
            container: singleEnv.container,
            html: '<p>single-err</p>',
            trustTier: 'isolated',
            reportError: (ctx, err) => reported.push({ ctx, err }),
        });

        assert.throws(() => handle.dispose(), (err) => err === singleErr);
        assert.equal(singleEnv.removeListenerCalls, 1);
        assert.equal(singleEnv.clearAttrCalls, 1);
        assert.equal(singleEnv.iframeRemoveCalls, 1);
        assert.equal(reported.length, 1);
        assert.equal(reported[0].ctx, 'removeIframe');

        // Retry after error clears: winMsg & clearDoc skipped via doneSteps, removeIframe succeeds
        failRemoveIframe = false;
        handle.dispose();
        assert.equal(singleEnv.removeListenerCalls, 1, 'already-completed winMsg step must not rerun');
        assert.equal(singleEnv.clearAttrCalls, 1, 'already-completed clearDoc step must not rerun');
        assert.equal(singleEnv.iframeRemoveCalls, 2);
        assert.equal(singleEnv.container.children.length, 0);

        // Once teardownCompleted and no pending revokes, further dispose() is a pure no-op
        handle.dispose();
        assert.equal(singleEnv.iframeRemoveCalls, 2);
    });

    // 2. Multiple errors throw AggregateError AND finally still triggers retryPendingRevokes;
    //    subsequent dispose() when teardownCompleted but revoke still pending retries revoke until IPC recovers.
    let failRemoveListener = true;
    let failIframeRemove = true;
    let failRevoke = true;
    let revokeAttempts = 0;
    const listenerErr = new Error('removeEventListener failed');
    const domRemoveErr = new Error('iframe.remove failed');

    const multiEnv = createSandboxTestEnv({
        onRemoveListener: () => {
            if (failRemoveListener) throw listenerErr;
        },
        onIframeRemove: () => {
            if (failIframeRemove) throw domRemoveErr;
        },
    });

    await withSandboxWindow(multiEnv, async () => {
        const regGate = Promise.withResolvers();
        const reported = [];

        multiEnv.fakeWindow.isTauri = true;
        multiEnv.fakeWindow.__TAURI_INTERNALS__ = {
            invoke: (command) => {
                if (command === 'register_sandbox_document') return regGate.promise;
                if (command === 'revoke_sandbox_document') {
                    revokeAttempts += 1;
                    if (failRevoke) return Promise.reject(new Error(`revoke failed #${revokeAttempts}`));
                    return Promise.resolve(null);
                }
                throw new Error(`Unexpected command: ${command}`);
            },
            convertFileSrc: (filePath, protocol) => `${protocol}://localhost/${filePath}`,
        };

        const handle = mountCodePreviewSandbox({
            container: multiEnv.container,
            html: '<p>multi-err-revoke</p>',
            trustTier: 'isolated',
            reportError: (ctx, err) => reported.push({ ctx, err }),
        });

        regGate.resolve('tok-teardown-retry');
        await flushMicrotasks();
        assert.equal(handle.iframe.src, 'tt-sandbox://localhost/tok-teardown-retry');

        // First dispose(): both winMsg and removeIframe fail -> throws AggregateError, clearDoc ran & started revoke attempt #1
        assert.throws(
            () => handle.dispose(),
            (err) => err instanceof AggregateError && err.errors.length === 2 && err.errors[0] === listenerErr && err.errors[1] === domRemoveErr,
        );
        await flushMicrotasks();
        assert.equal(revokeAttempts, 1, 'clearDoc initiated revoke attempt #1 despite AggregateError');

        // Second dispose(): teardown steps now succeed (teardownCompleted = true), finally retries revoke (#2, still failing)
        failRemoveListener = false;
        failIframeRemove = false;
        handle.dispose();
        await flushMicrotasks();
        assert.equal(revokeAttempts, 2, 'finally must retry pending revoke during second dispose()');
        assert.equal(multiEnv.iframeRemoveCalls, 2);

        // Third dispose(): teardownCompleted is true, BUT revoke is STILL pending -> bypasses early return and retries revoke (#3, now succeeds!)
        failRevoke = false;
        handle.dispose();
        await flushMicrotasks();
        assert.equal(revokeAttempts, 3, 'dispose() with pending revoke must retry revoke even after teardownCompleted');
        assert.equal(multiEnv.iframeRemoveCalls, 2, 'completed teardown steps must not rerun during revoke-only retry');

        // Fourth dispose(): both teardownCompleted and revoke done -> pure no-op
        handle.dispose();
        await flushMicrotasks();
        assert.equal(revokeAttempts, 3);
    });
});
