// @ts-check

import { getCurrentWindow, listen } from '../../../../tauri-bridge.js';

/**
 * @typedef {(reason: string) => unknown | Promise<unknown>} LifecycleFlushHandler
 */

export const TAURI_GRACEFUL_EXIT_EVENT = 'tauritavern-graceful-exit-requested';

/**
 * @param {{
 *   windowObject: Pick<Window, 'addEventListener' | 'removeEventListener'>;
 *   documentObject: Pick<Document, 'addEventListener' | 'removeEventListener' | 'visibilityState'>;
 *   listen?: (event: string, handler: () => Promise<void>) => Promise<() => void>;
 *   getCurrentWindow?: () => { destroy: () => Promise<void> };
 *   logger?: Pick<Console, 'error'>;
 * }} deps
 */
export function createLifecycleFlushService({
    windowObject, documentObject, listen: listenNative = listen,
    getCurrentWindow: currentWindow = getCurrentWindow, logger = console,
}) {
    /** @type {Map<string, { handler: LifecycleFlushHandler; priority: number }>} */
    const handlers = new Map();
    let installed = false;
    let suppressedForReload = false;
    /** @type {Promise<void> | null} */
    let flushPromise = null;
    let flushStarted = false;
    /** @type {string | null} */
    let nextReason = null;
    /** @type {(() => void) | null} */
    let nativeExitUnlisten = null;
    let nativeExitPending = false;

    /**
     * @param {string} name
     * @param {LifecycleFlushHandler} handler
     * @param {{ priority?: number }} [options]
     */
    function register(name, handler, { priority = 0 } = {}) {
        if (!name || typeof handler !== 'function') {
            throw new TypeError('Lifecycle flush handlers require a name and function');
        }
        if (!Number.isFinite(priority)) {
            throw new TypeError('Lifecycle flush handler priority must be finite');
        }

        handlers.set(name, { handler, priority });
        return () => {
            if (handlers.get(name)?.handler === handler) {
                handlers.delete(name);
            }
        };
    }

    /** @param {string} reason */
    function flush(reason) {
        if (suppressedForReload) {
            return Promise.resolve();
        }
        if (flushPromise) {
            // Once handlers have started, an earlier snapshot may no longer
            // cover this request. Coalesce late requests into one more pass.
            if (flushStarted) nextReason = reason;
            return flushPromise;
        }
        flushPromise = Promise.resolve().then(async () => {
            flushStarted = true;
            /** @type {unknown[]} */
            const failures = [];
            try {
                do {
                    const currentReason = nextReason ?? reason;
                    nextReason = null;
                    const orderedHandlers = Array.from(handlers.entries())
                        .sort((left, right) => left[1].priority - right[1].priority);
                    for (const [name, { handler }] of orderedHandlers) {
                        if (suppressedForReload) break;
                        try {
                            await handler(currentReason);
                        } catch (error) {
                            logger.error(`Lifecycle flush handler failed: ${name}`, error);
                            failures.push(error);
                        }
                    }
                } while (nextReason !== null && !suppressedForReload);
                if (failures.length) throw failures[0];
            } finally {
                flushStarted = false;
                nextReason = null;
                flushPromise = null;
            }
        });
        return flushPromise;
    }

    /** @param {string} reason */
    const flushInBackground = reason => void flush(reason).catch(error => {
        logger.error(`Lifecycle flush failed: ${reason}`, error);
    });

    const onPageHide = () => flushInBackground('pagehide');
    const onBeforeUnload = () => flushInBackground('beforeunload');
    const onVisibilityChange = () => {
        if (documentObject.visibilityState === 'hidden') {
            flushInBackground('visibilitychange:hidden');
        }
    };

    function installNativeExitHandler() {
        void listenNative(TAURI_GRACEFUL_EXIT_EVENT, async () => {
            if (nativeExitPending) {
                return;
            }

            nativeExitPending = true;
            try {
                await flush('tauri:exit-requested');
                await currentWindow().destroy();
            } catch (error) {
                nativeExitPending = false;
                logger.error('Lifecycle flush failed; keeping the app open', error);
            }
        }).then(/** @param {() => void} unlisten */ unlisten => {
            if (installed) {
                nativeExitUnlisten = unlisten;
            } else {
                unlisten();
            }
        }).catch(/** @param {unknown} error */ error => {
            logger.error('Failed to install the native exit handler', error);
        });
    }

    function install() {
        if (installed || suppressedForReload) {
            return;
        }

        installed = true;
        windowObject.addEventListener('pagehide', onPageHide);
        windowObject.addEventListener('beforeunload', onBeforeUnload);
        documentObject.addEventListener('visibilitychange', onVisibilityChange);
        installNativeExitHandler();
    }

    function uninstall() {
        if (!installed) {
            return;
        }

        installed = false;
        windowObject.removeEventListener('pagehide', onPageHide);
        windowObject.removeEventListener('beforeunload', onBeforeUnload);
        documentObject.removeEventListener('visibilitychange', onVisibilityChange);
        nativeExitUnlisten?.();
        nativeExitUnlisten = null;
        nativeExitPending = false;
    }

    function suppressForReload() {
        suppressedForReload = true;
        uninstall();
    }

    return {
        register,
        flush,
        install,
        uninstall,
        suppressForReload,
        waitForIdle: () => flushPromise ?? Promise.resolve(),
    };
}

/** @type {ReturnType<typeof createLifecycleFlushService> | undefined} */
let defaultService;

function getDefaultService() {
    if (!defaultService) {
        const noopTarget = {
            addEventListener() {},
            removeEventListener() {},
            visibilityState: 'visible',
        };
        defaultService = createLifecycleFlushService({
            windowObject: typeof window !== 'undefined' ? window : noopTarget,
            documentObject: typeof document !== 'undefined' ? document : /** @type {any} */ (noopTarget),
        });
    }
    return defaultService;
}

/**
 * @param {string} name
 * @param {LifecycleFlushHandler} handler
 * @param {{ priority?: number }} [options]
 */
export function registerLifecycleFlushHandler(name, handler, options) {
    return getDefaultService().register(name, handler, options);
}

/** @param {string} reason */
export function flushLifecycleState(reason) {
    return getDefaultService().flush(reason);
}

export function installLifecycleFlushHandlers() {
    getDefaultService().install();
}

export function suppressLifecycleFlushForReload() {
    getDefaultService().suppressForReload();
}
