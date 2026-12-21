// @ts-check

import { getTauriTavernSettings, invoke, listen } from '../../../tauri-bridge.js';
import { initializeChatVirtualization } from '../services/chat-surface/chat-virtualization-state.js';
import { installBackendErrorBridge } from './backend-error-bridge.js';

const TAURI_STARTUP_STATUS_EVENT = 'tauritavern-startup-status';
const FRONTEND_STARTUP_STATUS_EVENT = 'tauritavern:startup-status';
const STARTUP_BACKEND_STAGE_KEY = '__TAURITAVERN_STARTUP_BACKEND_STAGE__';

/**
 * @typedef {Window & {
 *   __TAURITAVERN_STARTUP_BACKEND_STAGE__?: string;
 * }} StartupStatusWindow
 * @typedef {{
 *   patchFetch: (targetWindow?: Window) => void;
 *   patchJQueryAjax: (targetWindow?: Window) => void;
 * }} TauriIntegrationInterceptors
 * @typedef {{
 *   patchWindow: (targetWindow?: Window) => void;
 * }} TauriIntegrationDownloadBridge
 */

/**
 * @param {import('../context/types.js').TauriMainContext} context
 * @param {TauriIntegrationInterceptors} interceptors
 * @param {TauriIntegrationDownloadBridge} downloadBridge
 * @param {boolean} perfEnabled
 * @param {Promise<unknown> | null | undefined} perfReadyPromise
 * @param {(name: string, detail?: unknown) => void} safePerfMark
 */
export async function initializeTauriIntegration(
    context,
    interceptors,
    downloadBridge,
    perfEnabled,
    perfReadyPromise,
    safePerfMark,
) {
    if (perfEnabled && perfReadyPromise) {
        try {
            await perfReadyPromise;
        } catch {
            // Ignore perf HUD load failures.
        }
    }

    if (perfEnabled) {
        safePerfMark('tt:tauri:init:start');
    }

    await installBackendErrorBridge();
    if (perfEnabled) {
        safePerfMark('tt:tauri:init:error-bridge-ready');
    }

    const startupWindow = /** @type {StartupStatusWindow} */ (window);
    const unlistenStartupStatus = await listen(
        TAURI_STARTUP_STATUS_EVENT,
        (/** @type {{ payload?: unknown } | null | undefined} */ event) => {
            const stage = typeof event?.payload === 'string' ? event.payload.trim() : '';
            if (!stage) {
                return;
            }
            startupWindow[STARTUP_BACKEND_STAGE_KEY] = stage;
            window.dispatchEvent(new CustomEvent(FRONTEND_STARTUP_STATUS_EVENT, { detail: { stage } }));
        },
    );
    try {
        await invoke('wait_for_backend_ready');
    } finally {
        unlistenStartupStatus();
        delete startupWindow[STARTUP_BACKEND_STAGE_KEY];
    }
    if (perfEnabled) {
        safePerfMark('tt:tauri:init:backend-ready');
    }

    initializeChatVirtualization(await getTauriTavernSettings());

    // Re-apply runtime patches in case third-party code recreated fetch/jQuery or download bindings after bootstrap.
    interceptors.patchFetch();
    interceptors.patchJQueryAjax();
    downloadBridge.patchWindow();
}
