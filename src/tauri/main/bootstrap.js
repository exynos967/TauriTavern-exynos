import { installWindowLayout } from '../../scripts/util/window-layout.js';
import { installWindowBackdrop } from '../../scripts/window-backdrop.js';
import { installDrawerBar } from '../../scripts/drawer-bar.js';
import { invoke } from '../../tauri-bridge.js';
import { eventSource, event_types } from '../../scripts/events.js';
import { createTauriMainContext } from './context.js';
import { setActiveHostContext } from './context/runtime-context.js';
import { installCompatHttp } from './routes/install-compat-http.js';
import { createDownloadBridge } from './download-bridge.js';
import { installBackNavigationBridge } from './back-navigation.js';
import { installNativeShareBridge } from './share-target-bridge.js';
import { deliverBlob, deliverRemoteFile } from '../../scripts/file-export.js';
import { showExportFailureToast, showExportSuccessToast } from '../../scripts/download-feedback.js';
import { hostPlatform, isDesktopHost, isMobileHost } from '../../scripts/util/host-identity.js';
import { installMobileRuntimeCompat } from './compat/mobile/mobile-runtime-compat.js';
import { installMobileWindowOpenCompat } from './compat/mobile/mobile-window-open-compat.js';
import { installDialogPolyfillCoverage } from './compat/dialog/dialog-polyfill-coverage.js';
import { installJQueryDelegationPerf } from './compat/jquery-delegation-perf.js';
import { DEFAULT_TRACE_HEADER } from './kernel/tracing/trace.js';
import { confirmImageDownload } from './adapters/st/image-download-popup.js';
import { installDesktopFullscreenShortcut, leaveDesktopFullscreenForShutdown } from './adapters/window/desktop-fullscreen-shortcut.js';
import { installChatApi } from './api/chat.js';
import { installChatSurfaceApi } from './api/chat-surface.js';
import { installCharacterCardsApi } from './api/character-cards.js';
import { installAgentApi } from './api/agent.js';
import { installDevApi } from './api/dev.js';
import { installExtensionStoreApi } from './api/extension-store.js';
import { installLayoutApi } from './api/layout.js';
import { installLlmConnectionsApi } from './api/llm-connection.js';
import { installMcpApi } from './api/mcp.js';
import { installSkillApi } from './api/skill.js';
import { installPromptTemplateApi } from './api/prompt-template.js';
import { installWorldInfoApi } from './api/world-info.js';
import { initializeTauriIntegration } from './bootstrap/initialize-tauri-integration.js';
import { installFrontendLogCapture, setFrontendLogBackendForwardingEnabled } from './services/dev-logging/frontend-log-capture.js';
import { registerLifecycleFlushHandler } from './services/lifecycle/lifecycle-flush-service.js';
import { advanceSettingsRevisionAfterNativeGlobalWrite } from '../../scripts/tauri/setting/settings-persistence.js';
import { runScheduledWebStorageCleanup } from './services/web-storage/web-storage.js';
let bootstrapped = false;
const HOST_ABI_VERSION = 2;

function isPerfHudEnabled() {
    try {
        const flag = globalThis.__TAURITAVERN_PERF_ENABLED__;
        if (typeof flag === 'boolean') {
            return flag;
        }
    } catch {
        // Ignore global access failures.
    }

    try {
        if (globalThis.localStorage?.getItem('tt:perf') === '1') {
            return true;
        }
    } catch {
        // Ignore storage access failures.
    }

    try {
        const search = String(globalThis.location?.search || '');
        if (!search) {
            return false;
        }
        const params = new URLSearchParams(search);
        return params.get('ttPerf') === '1' || params.get('tt_perf') === '1';
    } catch {
        return false;
    }
}

function safePerfMark(name, detail) {
    try {
        globalThis.performance?.mark?.(name, detail ? { detail } : undefined);
    } catch {
        // Ignore unsupported mark calls.
    }
}

function safePerfMeasure(name, startMark, endMark) {
    try {
        globalThis.performance?.measure?.(name, startMark, endMark);
    } catch {
        // Ignore unsupported measure calls.
    }
}

/**
 * Stable platform ABI for vendor / third-party scripts.
 *
 * Keep this object minimal: it should be an API surface, not a dumping ground.
 *
 * @param {import('./context/types.js').TauriMainContext} context
 * @returns {TauriTavernHostAbi}
 */
function installHostAbi(context) {
    const hostAbi = {
        abiVersion: HOST_ABI_VERSION,
        traceHeader: DEFAULT_TRACE_HEADER,
        ready: null,
        invoke: {
            safeInvoke: context.safeInvoke,
            invalidate: context.invalidateInvoke,
            invalidateAll: context.invalidateInvokeAll,
            flush: context.flushInvokes,
            flushAll: context.flushAllInvokes,
            broker: context.invokeBroker,
        },
        assets: {
            thumbnailUrl: window.__TAURITAVERN_THUMBNAIL__,
            backgroundPath: window.__TAURITAVERN_BACKGROUND_PATH__,
        },
        api: {},
    };
    window.__TAURITAVERN__ = hostAbi;
    return hostAbi;
}

export function bootstrapTauriMain() {
    if (bootstrapped) {
        return;
    }
    bootstrapped = true;
    const webStorageCleanup = runScheduledWebStorageCleanup();

    const perfEnabled = isPerfHudEnabled();
    let perfReadyPromise = null;
    if (perfEnabled) {
        safePerfMark('tt:tauri:bootstrap:start');
    }
    const isMobile = isMobileHost();
    if (isMobile) installMobileRuntimeCompat();

    installFrontendLogCapture();
    installDialogPolyfillCoverage();
    if (isDesktopHost()) {
        installDesktopFullscreenShortcut();
        registerLifecycleFlushHandler('desktop-fullscreen', leaveDesktopFullscreenForShutdown);
    }

    installBackNavigationBridge();
    installNativeShareBridge();

    const context = createTauriMainContext({ invoke });
    setActiveHostContext(context);
    const hostAbi = installHostAbi(context);
    const { api } = hostAbi;
    installLayoutApi(api, context); installChatApi(api, context); installChatSurfaceApi(api); installCharacterCardsApi(api, context);
    installAgentApi(api, context);
    installLlmConnectionsApi(api, context); installMcpApi(api, context); installSkillApi(api, context); installDevApi(api, context); installExtensionStoreApi(api, context); installWorldInfoApi(api, context);
    installPromptTemplateApi(api, {
        ...context,
        captureGlobalVariablesSnapshot: () => {
            const persistence = window.__tauritavernSettingsPersistence;
            if (typeof persistence?.captureGlobalVariablesSnapshot === 'function') {
                return persistence.captureGlobalVariablesSnapshot();
            }
            return null;
        },
        onSettingsRevisionTransition: (transition, reconciledGlobals = null, preIpcSnapshot = null) => {
            const persistence = window.__tauritavernSettingsPersistence;
            if (typeof persistence?.reconcileNativeSettingsWrite === 'function') {
                return persistence.reconcileNativeSettingsWrite(transition, reconciledGlobals, preIpcSnapshot);
            }
            return (persistence?.advanceSettingsRevisionAfterNativeGlobalWrite ?? advanceSettingsRevisionAfterNativeGlobalWrite)(
                transition,
                reconciledGlobals,
            );
        },
    });
    if (perfEnabled) {
        perfReadyPromise = import('./perf/perf-hud.js')
            .then(({ installPerfHud }) => installPerfHud({ context }))
            .catch((error) => {
                console.warn('TauriTavern: Failed to load perf HUD:', error);
                return null;
            });
        window.__TAURITAVERN_PERF_READY__ = perfReadyPromise;
    }
    const originalFetch = window.fetch.bind(window);
    const downloadBridge = createDownloadBridge({
        deliverBlob,
        deliverRemoteFile,
        originalFetch,
        notifyDownloadResult: showExportSuccessToast,
        notifyDownloadError: showExportFailureToast,
        // Android WebView has no image context menu, so the bridge supplies that default action.
        confirmImageDownload: hostPlatform() === 'android' ? confirmImageDownload : null,
    });

    const patchCompatHttp = installCompatHttp(context);
    installJQueryDelegationPerf();
    downloadBridge.patchWindow();
    if (isMobile) installMobileWindowOpenCompat();
    const readyPromise = Promise.all([
        initializeTauriIntegration(
            context,
            downloadBridge,
            perfEnabled,
            perfReadyPromise,
            safePerfMark,
            patchCompatHttp,
        ),
        // Extensions load after readiness, so none of them can reopen a database scheduled for deletion.
        webStorageCleanup.catch(() => null),
    ]).then(() => undefined);
    const runAfterTauriReady = (callback) => {
        void readyPromise.then(callback, () => {});
    };
    window.__TAURITAVERN_MAIN_READY__ = readyPromise;
    window.__TAURITAVERN__.ready = readyPromise;

    runAfterTauriReady(() => setFrontendLogBackendForwardingEnabled(true));
    runAfterTauriReady(() => {
        installWindowBackdrop(context);
        installDrawerBar(context);
        void installWindowLayout(context).catch(error => console.error('[TauriTavern] Window layout:', error));
    });

    runAfterTauriReady(() => import('../../scripts/tauri/setting/setting-panel.js')
        .then(({ installTauriTavernSettingsPanel }) => installTauriTavernSettingsPanel())
        .catch((error) => { console.warn('TauriTavern: Failed to load settings panels:', error); }));
    eventSource.once(event_types.APP_READY, () => {
        void import('../../scripts/tauri/setting/web-storage.js')
            .then(({ installWebStorage }) => installWebStorage(webStorageCleanup))
            .catch((error) => { console.error('TauriTavern: Failed to install web storage:', error); });
    });
    // This panel imports application state as well as rendering it.
    eventSource.once(event_types.APP_READY, () => {
        void import('../../scripts/tauri/generation-params/panel.js')
            .then(({ installGenerationParamsPanel }) => installGenerationParamsPanel())
            .catch((error) => { console.error('TauriTavern: Failed to install generation parameter panel:', error); });
    });
    runAfterTauriReady(() => import('./services/dynamic-theme/install.js')
        .then(({ installDynamicTheme }) => installDynamicTheme()));

    if (perfEnabled) {
        readyPromise
            .then(() => {
                safePerfMark('tt:tauri:ready');
                safePerfMeasure('tt:tauri:ready', 'tt:tauri:bootstrap:start', 'tt:tauri:ready');
            })
            .catch(() => {});
    }
}
