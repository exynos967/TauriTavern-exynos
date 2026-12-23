// @ts-check

import { getTauriTavernSettings, invoke, listen } from '../../../tauri-bridge.js';
import { advanceActiveChatRevision } from '../../../scripts/tauri/chat/commit.js';
import { initializeChatVirtualization } from '../services/chat-surface/chat-virtualization-state.js';
import { installBackendErrorBridge } from './backend-error-bridge.js';
import { installSyncAppliedBridge } from './sync-applied-bridge.js';

const TAURI_STARTUP_STATUS_EVENT = 'tauritavern-startup-status';
const FRONTEND_STARTUP_STATUS_EVENT = 'tauritavern:startup-status';
const STARTUP_BACKEND_STAGE_KEY = '__TAURITAVERN_STARTUP_BACKEND_STAGE__';
const TAURI_CHAT_PROJECTION_REVISION_EVENT = 'chat:projection-revision-advanced';

/**
 * @typedef {Window & {
 *   __TAURITAVERN_STARTUP_BACKEND_STAGE__?: string;
 * }} StartupStatusWindow
 * @typedef {{
 *   patchWindow: (targetWindow?: Window) => void;
 * }} TauriIntegrationDownloadBridge
 */

/**
 * @param {import('../context/types.js').TauriMainContext} context
 * @param {TauriIntegrationDownloadBridge} downloadBridge
 * @param {() => void} patchCompatHttp
 * @param {boolean} perfEnabled
 * @param {Promise<unknown> | null | undefined} perfReadyPromise
 * @param {(name: string, detail?: unknown) => void} safePerfMark
 */
export async function initializeTauriIntegration(
    context,
    downloadBridge,
    perfEnabled,
    perfReadyPromise,
    safePerfMark,
    patchCompatHttp,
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

    await installSyncAppliedBridge(context);
    if (perfEnabled) {
        safePerfMark('tt:tauri:init:sync-applied-bridge-ready');
    }

    await listen(
        TAURI_CHAT_PROJECTION_REVISION_EVENT,
        (/** @type {{ payload?: { target?: unknown; chatRevision?: unknown } } | null | undefined} */ event) => {
            const payload = event?.payload;
            if (payload?.target && typeof payload.target === 'object' && payload.chatRevision != null) {
                advanceActiveChatRevision(payload.target, payload.chatRevision);
            }
        },
    );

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

    patchCompatHttp();
    initializeChatVirtualization(await getTauriTavernSettings());

    // Re-apply download bindings in case third-party scripts touched window download helpers after bootstrap.
    downloadBridge.patchWindow();
}
