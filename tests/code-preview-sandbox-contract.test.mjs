import test from 'node:test';
import assert from 'node:assert/strict';

import {
    CODE_PREVIEW_ISOLATED_SANDBOX_ATTR,
    CODE_PREVIEW_TRUSTED_SANDBOX_ATTR,
    buildCodePreviewSrcdoc,
    mountSandboxDocument,
} from '../src/tauri/main/services/code-preview/code-preview-document.js';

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
