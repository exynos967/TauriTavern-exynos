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

test('sandbox message listener rejects spoofed sibling iframe, self-window, wrong nonce, wrong type, invalid height, and post-dispose messages', async () => {
    const container = createHostContainer();
    const reportedHeights = [];
    const errors = [];

    const handle = mountCodePreviewSandbox({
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
    });
    window.postMessage({ type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce: realNonce, height: 8888 }, '*');
    window.postMessage('self_marker', '*');
    await selfDone;
    expect(parseInt(handle.iframe.style.height, 10)).toBe(baselineHeight);

    // 3. Victim iframe sending wrong nonce, wrong type, and non-positive/non-finite heights must be rejected
    const badPayloads = [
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
        });
        handle.iframe.contentWindow.postMessage({ cmd: 'send-bad', payload }, '*');
        await seen;
    }
    expect(parseInt(handle.iframe.style.height, 10)).toBe(baselineHeight);

    // 4. After dispose(), iframe is detached and subsequent messages are ignored
    const countBeforeDispose = reportedHeights.length;
    handle.dispose();
    expect(handle.iframe.isConnected).toBe(false);
    window.postMessage({ type: CODE_PREVIEW_HEIGHT_MESSAGE_TYPE, nonce: realNonce, height: 600 }, '*');
    await Promise.resolve();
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
