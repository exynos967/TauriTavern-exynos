import { expect, onTestFinished, test } from '@rstest/core';
import { importFrontend } from '../helpers/frontend.mjs';

const { mountCodePreviewSandbox } = await importFrontend('tauri/main/services/code-preview/code-preview-sandbox.js');
const {
    CODE_PREVIEW_HEIGHT_MESSAGE_TYPE,
    CODE_PREVIEW_TRUSTED_SANDBOX_ATTR,
} = await importFrontend('tauri/main/services/code-preview/code-preview-document.js');

function extractNonceFromSrcdoc(srcdoc) {
    const match = /const NONCE = "([^"]+)";/.exec(String(srcdoc ?? ''));
    if (!match) {
        throw new Error('Failed to locate session nonce in sandbox srcdoc');
    }
    return match[1];
}

function createHostContainer() {
    const container = document.createElement('div');
    container.style.cssText = 'width: 480px;';
    document.body.append(container);
    onTestFinished(() => container.remove());
    return container;
}

test('real sandboxed iframe measures layout and updates height via nonce-verified cross-window postMessage', async () => {
    const container = createHostContainer();
    const reportedHeights = [];

    const handle = mountCodePreviewSandbox({
        container,
        html: `
            <div id="box" style="height: 360px;">Initial tall content</div>
            <script>
                window.addEventListener('message', (event) => {
                    if (event.data === 'grow') {
                        document.getElementById('box').style.height = '520px';
                    }
                });
            </script>
        `,
        trustTier: 'isolated',
        minHeight: 160,
        onHeightChange: (height) => reportedHeights.push(height),
    });
    onTestFinished(() => handle.dispose());

    expect(handle.iframe.getAttribute('sandbox')).not.toContain('allow-same-origin');
    expect(handle.iframe.referrerPolicy).toBe('no-referrer');

    await expect.poll(() => parseInt(handle.iframe.style.height, 10)).toBeGreaterThanOrEqual(360);
    expect(reportedHeights.at(-1)).toBeGreaterThanOrEqual(360);

    // Dynamic growth inside the iframe triggers ResizeObserver/MutationObserver -> real postMessage resize
    handle.iframe.contentWindow.postMessage('grow', '*');
    await expect.poll(() => parseInt(handle.iframe.style.height, 10)).toBeGreaterThanOrEqual(520);
    expect(reportedHeights.at(-1)).toBeGreaterThanOrEqual(520);
});

test('an offscreen card keeps running but resynchronizes its height only when visible again', async () => {
    const container = createHostContainer();
    const handle = mountCodePreviewSandbox({
        container, trustTier: 'isolated', minHeight: 120,
        html: `<div id="box" style="height:320px"></div>
            <script>
                addEventListener('message', event => {
                    if (event.data !== 'grow-card') return;
                    document.getElementById('box').style.height = '610px';
                    parent.postMessage('card-updated', '*');
                });
            </script>`,
    });
    onTestFinished(() => handle.dispose());
    const height = () => parseInt(handle.iframe.style.height, 10);
    await expect.poll(height).toBeGreaterThanOrEqual(320);
    const before = height();
    const settled = () => new Promise(resolve => requestAnimationFrame(() => requestAnimationFrame(() => requestAnimationFrame(resolve))));
    container.style.transform = 'translateX(-5000px)';
    await settled();
    let updated = false;
    const onMessage = event => {
        if (event.source === handle.iframe.contentWindow && event.data === 'card-updated') updated = true;
    };
    window.addEventListener('message', onMessage);
    onTestFinished(() => window.removeEventListener('message', onMessage));
    handle.iframe.contentWindow.postMessage('grow-card', '*');
    await expect.poll(() => updated).toBe(true);
    await settled();
    expect(height()).toBe(before);
    container.style.transform = '';
    await expect.poll(height).toBeGreaterThanOrEqual(610);
});

test('sandbox message listener rejects spoofed sibling iframe, self-window, wrong nonce, wrong type, invalid height, and post-dispose messages', async () => {
    const container = createHostContainer();
    const reportedHeights = [];
    const errors = [];

    let handle;
    let disposeOnNextVictimHeight = false;
    let resolveDisposedOnMessage = null;
    const onBeforeSandboxMessage = (ev) => {
        if (disposeOnNextVictimHeight && ev.source === handle?.iframe?.contentWindow && ev.data?.height === 600) {
            disposeOnNextVictimHeight = false;
            handle.dispose();
            resolveDisposedOnMessage?.();
        }
    };
    window.addEventListener('message', onBeforeSandboxMessage);
    onTestFinished(() => window.removeEventListener('message', onBeforeSandboxMessage));

    const sandboxMessageListeners = new Set();
    let trackingMount = false;
    const origAddDesc = Object.getOwnPropertyDescriptor(window, 'addEventListener');
    const origRemoveDesc = Object.getOwnPropertyDescriptor(window, 'removeEventListener');
    const origAdd = window.addEventListener;
    const origRemove = window.removeEventListener;
    window.addEventListener = function trackedAddEventListener(type, listener, options) {
        if (trackingMount && type === 'message') {
            sandboxMessageListeners.add(listener);
        }
        return origAdd.call(this, type, listener, options);
    };
    window.removeEventListener = function trackedRemoveEventListener(type, listener, options) {
        if (type === 'message') {
            sandboxMessageListeners.delete(listener);
        }
        return origRemove.call(this, type, listener, options);
    };
    onTestFinished(() => {
        if (origAddDesc) Object.defineProperty(window, 'addEventListener', origAddDesc);
        else delete window.addEventListener;
        if (origRemoveDesc) Object.defineProperty(window, 'removeEventListener', origRemoveDesc);
        else delete window.removeEventListener;
    });

    trackingMount = true;
    try {
        handle = mountCodePreviewSandbox({
            container,
            html: `
                <div style="height: 240px;">Victim</div>
                <script>
                    window.addEventListener('message', (event) => {
                        if (event.data && event.data.cmd === 'send-bad') {
                            window.parent.postMessage(event.data.payload, '*');
                        }
                    });
                </script>
            `,
            trustTier: 'isolated',
            minHeight: 180,
            onHeightChange: (height) => {
                reportedHeights.push(height);
                if (height >= 240) {
                    throw new Error('height callback boom');
                }
            },
            reportError: (ctx, err) => errors.push({ ctx, err }),
        });
    } finally {
        trackingMount = false;
    }
    onTestFinished(() => handle.dispose());
    expect(sandboxMessageListeners.size).toBe(1);

    await expect.poll(() => parseInt(handle.iframe.style.height, 10)).toBeGreaterThanOrEqual(240);
    const baselineHeight = parseInt(handle.iframe.style.height, 10);
    // Throwing onHeightChange was isolated and reported without losing height update
    expect(errors.some((e) => e.ctx === 'onHeightChange')).toBe(true);

    const realNonce = extractNonceFromSrcdoc(handle.iframe.srcdoc);

    // 1. Sibling attacker iframe with the EXACT victim sessionNonce must be rejected (event.source mismatch)
    const attacker = document.createElement('iframe');
    attacker.setAttribute('sandbox', 'allow-scripts');
    attacker.srcdoc = `<script>
        window.parent.postMessage({
            type: ${JSON.stringify(CODE_PREVIEW_HEIGHT_MESSAGE_TYPE)},
            nonce: ${JSON.stringify(realNonce)},
            height: 9999
        }, '*');
        window.parent.postMessage({ type: 'attacker_done' }, '*');
    </script>`;
    const attackerDone = new Promise((resolve) => {
        const onMsg = (ev) => {
            if (ev.source === attacker.contentWindow && ev.data?.type === 'attacker_done') {
                window.removeEventListener('message', onMsg);
                resolve();
            }
        };
        window.addEventListener('message', onMsg);
        onTestFinished(() => window.removeEventListener('message', onMsg));
    });
    document.body.append(attacker);
    onTestFinished(() => attacker.remove());
    await attackerDone;
    expect(parseInt(handle.iframe.style.height, 10)).toBe(baselineHeight);

    // 2. Self-window postMessage with exact sessionNonce must be rejected (event.source !== iframe.contentWindow)
    const selfDone = new Promise((resolve) => {
        const onMsg = (ev) => {
            if (ev.data === 'self_marker') {
                window.removeEventListener('message', onMsg);
                resolve();
            }
        };
        window.addEventListener('message', onMsg);
        onTestFinished(() => window.removeEventListener('message', onMsg));
    });
    window.postMessage({ type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce: realNonce, height: 8888 }, '*');
    window.postMessage('self_marker', '*');
    await selfDone;
    expect(parseInt(handle.iframe.style.height, 10)).toBe(baselineHeight);

    // 3. Victim iframe sending non-object data, wrong nonce, wrong type, and non-positive/non-finite heights must be rejected
    const badPayloads = [
        null,
        'string-data',
        { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce: 'wrong-nonce', height: 7777 },
        { type: 'wrong_type', nonce: realNonce, height: 7777 },
        { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce: realNonce, height: 0 },
        { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce: realNonce, height: -50 },
        { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce: realNonce, height: Number.NaN },
        { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce: realNonce, height: Number.POSITIVE_INFINITY },
        { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce: realNonce, height: 'bad' },
    ];
    for (const payload of badPayloads) {
        const seen = new Promise((resolve) => {
            const onMsg = (ev) => {
                if (ev.source === handle.iframe.contentWindow) {
                    window.removeEventListener('message', onMsg);
                    resolve();
                }
            };
            window.addEventListener('message', onMsg);
            onTestFinished(() => window.removeEventListener('message', onMsg));
        });
        handle.iframe.contentWindow.postMessage({ cmd: 'send-bad', payload }, '*');
        await seen;
    }
    expect(parseInt(handle.iframe.style.height, 10)).toBe(baselineHeight);

    // 4. dispose() detaches the window message listener, removes the iframe, and ignores an in-flight valid victim message
    const countBeforeDispose = reportedHeights.length;
    const disposedOnMessage = new Promise((resolve) => {
        resolveDisposedOnMessage = resolve;
    });
    disposeOnNextVictimHeight = true;
    handle.iframe.contentWindow.postMessage({
        cmd: 'send-bad',
        payload: { type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce: realNonce, height: 600 },
    }, '*');
    await disposedOnMessage;

    const postDisposeMarker = new Promise((resolve) => {
        const onMsg = (ev) => {
            if (ev.data === 'post_dispose_marker') {
                window.removeEventListener('message', onMsg);
                resolve();
            }
        };
        window.addEventListener('message', onMsg);
        onTestFinished(() => window.removeEventListener('message', onMsg));
    });
    window.postMessage('post_dispose_marker', '*');
    await postDisposeMarker;

    expect(handle.iframe.isConnected).toBe(false);
    expect(sandboxMessageListeners.size).toBe(0);
    expect(parseInt(handle.iframe.style.height, 10)).toBe(baselineHeight);
    expect(reportedHeights.length).toBe(countBeforeDispose);
});

test('isolated trustTier enforces opaque origin isolation while trusted tier enforces exact trusted sandbox attribute', async () => {
    const container = createHostContainer();

    const probeParentAccess = async (trustTier) => {
        const resultPromise = new Promise((resolve) => {
            const onMsg = (ev) => {
                if (ev.data?.type === 'parent_probe_result' && ev.data?.tier === trustTier) {
                    window.removeEventListener('message', onMsg);
                    resolve(ev.data.canAccessParentDocument);
                }
            };
            window.addEventListener('message', onMsg);
            onTestFinished(() => window.removeEventListener('message', onMsg));
        });
        const handle = mountCodePreviewSandbox({
            container,
            trustTier,
            html: `<script>
                let canAccess = false;
                try {
                    canAccess = Boolean(window.parent.document && window.parent.document.body);
                } catch {
                    canAccess = false;
                }
                window.parent.postMessage({ type: 'parent_probe_result', tier: ${JSON.stringify(trustTier)}, canAccessParentDocument: canAccess }, '*');
            </script>`,
        });
        onTestFinished(() => handle.dispose());
        return { handle, canAccess: await resultPromise };
    };

    const isolated = await probeParentAccess('isolated');
    expect(isolated.canAccess).toBe(false);

    const trusted = await probeParentAccess('trusted');
    expect(trusted.handle.iframe.getAttribute('sandbox')).toBe(CODE_PREVIEW_TRUSTED_SANDBOX_ATTR);
    expect(trusted.canAccess).toBe(true);
});
