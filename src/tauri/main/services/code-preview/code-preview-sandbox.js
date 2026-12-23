// @ts-check

import {
    CODE_PREVIEW_HEIGHT_MESSAGE_TYPE,
    CODE_PREVIEW_ISOLATED_SANDBOX_ATTR,
    CODE_PREVIEW_TRUSTED_SANDBOX_ATTR,
    buildCodePreviewSrcdoc,
    collectSmartThemeCssVars,
    mountSandboxDocument,
} from './code-preview-document.js';

const DEFAULT_MIN_HEIGHT_PX = 220;

/** Generates a one-time cryptographic nonce for height message verification. */
function createSessionNonce() {
    const bytes = new Uint8Array(16);
    globalThis.crypto.getRandomValues(bytes);
    return Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
}

/** @param {string} context @param {unknown} error */
function defaultReportError(context, error) {
    try {
        console.warn(`TauriTavern: Code preview sandbox error (${context}):`, error);
    } catch {
        // Ignore logger failures.
    }
}

/**
 * @typedef {object} MountCodePreviewSandboxOptions
 * @property {HTMLElement} container
 * @property {string} html
 * @property {'isolated' | 'trusted'} [trustTier]
 * @property {string} [sandboxAttr]
 * @property {number} [minHeight]
 * @property {string} [iframeClassName]
 * @property {(heightPx: number) => void} [onHeightChange]
 * @property {(error: Error) => void} [onMountFailed]
 * @property {(context: string, error: unknown) => void} [reportError]
 */

/**
 * Mounts an isolated or explicitly trusted HTML code preview iframe with fail-closed
 * `tt-sandbox` URI mounting and nonce-verified auto-height updates.
 *
 * @param {MountCodePreviewSandboxOptions} options
 */
export function mountCodePreviewSandbox({
    container,
    html,
    trustTier = 'isolated',
    sandboxAttr,
    minHeight = DEFAULT_MIN_HEIGHT_PX,
    iframeClassName = 'mes-code-preview-frame',
    onHeightChange,
    onMountFailed,
    reportError,
}) {
    if (trustTier !== 'isolated' && trustTier !== 'trusted') {
        throw new Error(`Invalid code preview trust tier: ${String(trustTier)}`);
    }

    const effectiveSandboxAttr = sandboxAttr ?? (
        trustTier === 'trusted' ? CODE_PREVIEW_TRUSTED_SANDBOX_ATTR : CODE_PREVIEW_ISOLATED_SANDBOX_ATTR
    );
    if (
        typeof effectiveSandboxAttr !== 'string'
        || (trustTier === 'trusted'
            ? effectiveSandboxAttr !== CODE_PREVIEW_TRUSTED_SANDBOX_ATTR
            : /\ballow-same-origin\b/i.test(effectiveSandboxAttr))
    ) {
        throw new Error(
            'Incompatible code preview sandbox permissions for this trust tier (`allow-same-origin`).',
        );
    }

    const sessionNonce = createSessionNonce();
    const effectiveMinHeight = typeof minHeight === 'number' && Number.isFinite(minHeight) && minHeight > 0
        ? minHeight
        : DEFAULT_MIN_HEIGHT_PX;

    let disposed = false;
    let failed = false;
    let listenerAttached = false;
    let teardownCompleted = false;
    /** @type {Set<string>} */
    const doneSteps = new Set();

    /** @param {string} ctx @param {unknown} err */
    const report = (ctx, err) => {
        try { (reportError ?? defaultReportError)(ctx, err); } catch { /* ignore */ }
    };

    const doc = container.ownerDocument ?? globalThis.document;
    const iframe = doc.createElement('iframe');
    iframe.className = iframeClassName;
    iframe.referrerPolicy = 'no-referrer';
    iframe.setAttribute('sandbox', effectiveSandboxAttr);
    iframe.title = 'HTML code preview';
    iframe.style.cssText = `width:100%;border:0;height:${effectiveMinHeight}px;`;

    /** @param {MessageEvent} event */
    function onWindowMessage(event) {
        if (disposed || failed) return;
        if (!iframe.contentWindow || event.source !== iframe.contentWindow) return;
        const data = event.data;
        if (!data || typeof data !== 'object') return;
        if (data.type !== CODE_PREVIEW_HEIGHT_MESSAGE_TYPE || data.nonce !== sessionNonce) return;
        const nextHeight = Number(data.height);
        if (!Number.isFinite(nextHeight) || nextHeight <= 0) return;
        const clamped = Math.max(effectiveMinHeight, Math.ceil(nextHeight));
        iframe.style.height = `${clamped}px`;
        if (typeof onHeightChange === 'function') {
            try {
                onHeightChange(clamped);
            } catch (err) {
                report('onHeightChange', err);
            }
        }
    }

    function detachListener() {
        if (!listenerAttached) return;
        window.removeEventListener('message', onWindowMessage);
        listenerAttached = false;
    }

    /** @type {ReturnType<typeof mountSandboxDocument> | null} */
    let sandboxDoc = null;

    /** @param {Error} error */
    function handleMountFailure(error) {
        if (disposed || failed) return;
        failed = true;
        detachListener();
        sandboxDoc?.abortMount();
        if (iframe.parentNode) {
            try { iframe.remove(); } catch (err) { report('removeFailedIframe', err); }
        }
        if (typeof onMountFailed === 'function') {
            try {
                onMountFailed(error);
            } catch (err) {
                report('onMountFailed', err);
            }
        }
    }

    const cssVars = collectSmartThemeCssVars(doc);
    const srcdocHtml = buildCodePreviewSrcdoc({
        html,
        sessionNonce,
        trustTier,
        cssVars,
    });

    window.addEventListener('message', onWindowMessage);
    listenerAttached = true;

    sandboxDoc = mountSandboxDocument(iframe, srcdocHtml, {
        trustTier,
        isDisposed: () => disposed || failed,
        reportError: report,
        onMountFailure: (err) => handleMountFailure(err),
    });

    if (!failed && !disposed) {
        container.append(iframe);
    }

    function runTeardown() {
        if (teardownCompleted) return;
        /** @type {unknown[]} */
        const errors = [];
        /** @param {string} key @param {() => void} fn @param {string} ctx */
        const step = (key, fn, ctx) => {
            if (doneSteps.has(key)) return;
            try {
                fn();
                doneSteps.add(key);
            } catch (err) {
                report(ctx, err);
                errors.push(err);
            }
        };
        step('winMsg', () => detachListener(), 'removeWindowMessageListener');
        step('clearDoc', () => sandboxDoc?.clearDocument(), 'clearIframeDocument');
        step('removeIframe', () => iframe.remove(), 'removeIframe');
        if (errors.length === 1) throw errors[0];
        if (errors.length > 1) throw new AggregateError(errors, 'TauriTavern: Code preview sandbox teardown failed');
        teardownCompleted = true;
    }

    return {
        iframe,
        dispose() {
            disposed = true;
            if (teardownCompleted && !sandboxDoc?.hasPendingRevoke()) return;
            try {
                runTeardown();
            } finally {
                void sandboxDoc?.retryPendingRevokes();
            }
        },
    };
}
