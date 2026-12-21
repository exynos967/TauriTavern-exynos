// @ts-check

const RUNTIME_SENTINEL = '__TAURITAVERN_DIALOG_POLYFILL_COVERAGE_RUNTIME__';

/**
 * @typedef {{ new (...args: never[]): unknown; prototype?: { showModal?: unknown } }} DialogElementConstructorLike
 * @typedef {typeof globalThis & {
 *   __TAURITAVERN_DIALOG_POLYFILL_COVERAGE_RUNTIME__?: boolean;
 *   HTMLDialogElement?: DialogElementConstructorLike;
 * }} DialogPolyfillRuntimeGlobal
 * @typedef {Window & {
 *   HTMLDialogElement?: DialogElementConstructorLike;
 * }} DialogPolyfillTargetWindow
 */

/**
 * Installs dialog-polyfill coverage in the current window (runtime realm).
 *
 * This is intentionally a no-op when the platform already supports
 * `HTMLDialogElement.prototype.showModal`.
 */
export async function installDialogPolyfillCoverageRuntime() {
    const runtimeGlobal = /** @type {DialogPolyfillRuntimeGlobal} */ (globalThis);
    if (runtimeGlobal[RUNTIME_SENTINEL]) {
        return;
    }
    runtimeGlobal[RUNTIME_SENTINEL] = true;

    if (!needsDialogPolyfill(runtimeGlobal)) {
        return;
    }

    const root = document.documentElement;
    if (!(root instanceof HTMLElement)) {
        throw new Error('installDialogPolyfillCoverageRuntime: documentElement not available');
    }

    ensureDialogPolyfillCssLoaded();

    const module = await import('../../../../lib/dialog-polyfill.esm.js');
    const dialogPolyfill = module?.default;
    if (!dialogPolyfill) {
        throw new Error('installDialogPolyfillCoverageRuntime: dialog-polyfill default export missing');
    }

    /**
     * @param {Element} element
     */
    const registerDialog = (element) => {
        if (element.localName !== 'dialog') {
            throw new Error('installDialogPolyfillCoverageRuntime: expected <dialog> element');
        }

        element.classList.add('poly_dialog');
        dialogPolyfill.registerDialog(element);
    };

    /**
     * @param {Node} node
     */
    const scan = (node) => {
        if (!(node instanceof Element)) {
            return;
        }

        if (node.localName === 'dialog') {
            registerDialog(node);
        }

        for (const dialog of node.querySelectorAll('dialog')) {
            registerDialog(dialog);
        }
    };

    scan(root);

    const observer = new MutationObserver((records) => {
        for (const record of records) {
            for (const addedNode of record.addedNodes) {
                scan(addedNode);
            }
        }
    });
    observer.observe(root, { childList: true, subtree: true });

    window.addEventListener('beforeunload', () => observer.disconnect(), { once: true });
}

/**
 * Installs dialog-polyfill coverage for the main window.
 *
 * @param {Window} [targetWindow]
 */
export function installDialogPolyfillCoverage(targetWindow = window) {
    if (!targetWindow || targetWindow !== window) {
        return;
    }

    const compatWindow = /** @type {DialogPolyfillTargetWindow} */ (targetWindow);
    if (!needsDialogPolyfill(compatWindow)) {
        return;
    }

    void installDialogPolyfillCoverageRuntime().catch((error) => {
        console.error('TauriTavern: Failed to install dialog polyfill coverage:', error);
    });
}

/**
 * @param {DialogPolyfillTargetWindow | DialogPolyfillRuntimeGlobal} targetWindow
 */
function needsDialogPolyfill(targetWindow) {
    try {
        const ctor = targetWindow.HTMLDialogElement;
        if (typeof ctor !== 'function') {
            return true;
        }

        return typeof ctor.prototype?.showModal !== 'function';
    } catch {
        return false;
    }
}

function ensureDialogPolyfillCssLoaded() {
    const cssHref = new URL('/lib/dialog-polyfill.css', globalThis.location?.href || import.meta.url).href;

    for (const sheet of Array.from(document.styleSheets)) {
        const href = sheet.href;
        if (!href) {
            continue;
        }
        if (href === cssHref || href.endsWith('/lib/dialog-polyfill.css')) {
            return;
        }
    }

    const link = document.createElement('link');
    link.rel = 'stylesheet';
    link.href = cssHref;
    link.addEventListener('error', (event) => {
        console.error('TauriTavern: Failed to load dialog polyfill stylesheet', { href: cssHref, event });
    });

    (document.head || document.documentElement).appendChild(link);
}

