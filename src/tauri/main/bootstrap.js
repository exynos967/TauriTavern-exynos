import { installWindowLayout } from '../../scripts/util/window-layout.js';
import { installWindowBackdrop } from '../../scripts/window-backdrop.js';
import { installDrawerBar } from '../../scripts/drawer-bar.js';
import { invoke } from '../../tauri-bridge.js';
import { eventSource, event_types } from '../../scripts/events.js';
import { createTauriMainContext } from './context.js';
import { createDownloadBridge } from './download-bridge.js';
import { createInterceptors } from './interceptors.js';
import { createRouteRegistry } from './router.js';
import { installBackNavigationBridge } from './back-navigation.js';
import { installNativeShareBridge } from './share-target-bridge.js';
import { deliverBlob, deliverRemoteFile } from '../../scripts/file-export.js';
import { showExportFailureToast, showExportSuccessToast } from '../../scripts/download-feedback.js';
import { hostPlatform, isDesktopHost, isMobileHost } from '../../scripts/util/host-identity.js';
import { installMobileRuntimeCompat } from './compat/mobile/mobile-runtime-compat.js';
import { installMobileWindowOpenCompat } from './compat/mobile/mobile-window-open-compat.js';
import { installDialogPolyfillCoverage } from './compat/dialog/dialog-polyfill-coverage.js';
import { installJQueryDelegationPerf } from './compat/jquery-delegation-perf.js';
import { createTraceIdFactory, DEFAULT_TRACE_HEADER } from './kernel/tracing/trace.js';
import { commandErrorResponse } from '../../scripts/util/command-error-utils.js';
import { isAbortError } from './kernel/abort-error.js';
import { installMainApiOptionParking } from './adapters/st/host-availability.js';
import { confirmImageDownload } from './adapters/st/image-download-popup.js';
import { installDesktopFullscreenShortcut, leaveDesktopFullscreenForShutdown } from './adapters/window/desktop-fullscreen-shortcut.js';
import { installChatApi } from './api/chat.js';
import { installChatSurfaceApi } from './api/chat-surface.js';
import { installCharacterCardsApi } from './api/character-cards.js';
import { installAgentApi } from './api/agent.js';
import { installDevApi } from './api/dev.js';
import { installExtensionStoreApi } from './api/extension-store.js';
import { installDbApi } from './api/db.js';
import { installLayoutApi } from './api/layout.js';
import { installLlmConnectionsApi } from './api/llm-connection.js';
import { installMcpApi } from './api/mcp.js';
import { installSkillApi } from './api/skill.js';
import { installTavernHelperApi } from './api/tavern-helper.js';
import { installWorldInfoApi } from './api/world-info.js';
import { initializeTauriIntegration } from './bootstrap/initialize-tauri-integration.js';
import { getMethod, getMethodHint, jsonResponse, ownedJsonResponse, readRequestBody, textResponse, toUrl } from './http-utils.js';
import { registerRoutes } from './routes/index.js';
import { installFrontendLogCapture, observeFrontendLogIframe, setFrontendLogBackendForwardingEnabled } from './services/dev-logging/frontend-log-capture.js';
import { registerLifecycleFlushHandler } from './services/lifecycle/lifecycle-flush-service.js';
import { subscribeDocumentObserver } from './services/dom-observer/document-observer-hub.js';
import { advanceSettingsRevisionAfterNativeGlobalWrite } from '../../scripts/tauri/setting/settings-persistence.js';
import { createScopedScriptRuntime } from './services/tavern-helper/scoped-script-runtime.js';
import { buildScopedRuntimeContextAndFallback } from './services/tavern-helper/scoped-script-utils.js';
import { attachForwardedTavernEvents, createTavernHelperHostRuntimeController, registerScopedScriptRuntimeReconciler, resolveScopedScriptRuntimeGateState } from './services/tavern-helper/host-runtime-gate.js';
import { refreshScopedRuntimeWithSnapshot, syncScopedRuntimeWithSnapshot } from './services/tavern-helper/mirror-validation.js';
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

function getWindowOrigin(targetWindow) {
    try {
        const origin = String(targetWindow?.location?.origin || '');
        if (!origin || origin === 'null') {
            return window.location.origin;
        }

        return origin;
    } catch {
        return window.location.origin;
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

function installSameOriginWindowPatches(interceptors, downloadBridge, { runtimeCompat } = {}) {
    const trackedIframes = new WeakSet();

    const patchWindow = (targetWindow) => {
        if (!targetWindow || getWindowOrigin(targetWindow) !== window.location.origin) {
            return;
        }

        runtimeCompat?.(targetWindow);

        interceptors.patchFetch(targetWindow);
        interceptors.patchJQueryAjax(targetWindow);
        downloadBridge.patchWindow(targetWindow);
    };

    const watchIframe = (iframeElement) => {
        if (!iframeElement || trackedIframes.has(iframeElement)) {
            return;
        }

        trackedIframes.add(iframeElement);

        const patchFromIframe = () => {
            try {
                patchWindow(iframeElement.contentWindow);
            } catch {
                // Ignore cross-origin access failures.
            }
        };

        iframeElement.addEventListener('load', patchFromIframe);
        patchFromIframe();
        observeFrontendLogIframe(iframeElement);
    };

    const scanForIframes = (rootNode) => {
        if (!(rootNode instanceof Element)) {
            return;
        }

        if (rootNode instanceof HTMLIFrameElement) {
            watchIframe(rootNode);
            return;
        }

        if (rootNode.childElementCount === 0) {
            return;
        }

        for (const iframeElement of rootNode.querySelectorAll('iframe')) {
            watchIframe(iframeElement);
        }
    };

    scanForIframes(document.documentElement);

    const unsubscribeIframes = subscribeDocumentObserver({
        onIframeAdded: watchIframe,
    });

    if (typeof window.open === 'function') {
        const originalOpen = window.open.bind(window);
        window.open = function patchedWindowOpen(...args) {
            const openedWindow = originalOpen(...args);
            if (!openedWindow) {
                return openedWindow;
            }

            let attempts = 0;
            const maxAttempts = 40;
            const timer = setInterval(() => {
                attempts += 1;
                if (openedWindow.closed || attempts >= maxAttempts) {
                    clearInterval(timer);
                    return;
                }

                if (getWindowOrigin(openedWindow) !== window.location.origin) {
                    return;
                }

                patchWindow(openedWindow);
                clearInterval(timer);
            }, 250);

            return openedWindow;
        };
    }

    window.addEventListener('beforeunload', () => unsubscribeIframes(), { once: true });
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

    installFrontendLogCapture({ observeIframes: false });
    installDialogPolyfillCoverage();
    if (isDesktopHost()) {
        installDesktopFullscreenShortcut();
        registerLifecycleFlushHandler('desktop-fullscreen', leaveDesktopFullscreenForShutdown);
    }

    installBackNavigationBridge();
    installNativeShareBridge();

    const context = createTauriMainContext({ invoke });
    const hostAbi = installHostAbi(context);
    const { api } = hostAbi;
    installLayoutApi(api, context); installChatApi(api, context); installChatSurfaceApi(api); installCharacterCardsApi(api, context);
    installAgentApi(api, context);
    installLlmConnectionsApi(api, context); installMcpApi(api, context); installSkillApi(api, context); installDevApi(api, context); installExtensionStoreApi(api, context); installDbApi(api, context); installWorldInfoApi(api, context); installTavernHelperApi(api, context);
    window.__tauritavernTavernHelper = api.tavernHelper;
    installTavernHelperHostRuntime(hostAbi, api);
    installMainApiOptionParking();
    if (perfEnabled) {
        perfReadyPromise = import('./perf/perf-hud.js')
            .then(({ installPerfHud }) => installPerfHud({ context }))
            .catch((error) => {
                console.warn('TauriTavern: Failed to load perf HUD:', error);
                return null;
            });
        window.__TAURITAVERN_PERF_READY__ = perfReadyPromise;
    }
    const router = createRouteRegistry();
    registerRoutes(router, context, { jsonResponse, ownedJsonResponse, textResponse });

    const nextTraceId = createTraceIdFactory('req');

    const canHandleRequest = (url, input, init, targetWindow = window) => {
        if (!url || url.origin !== getWindowOrigin(targetWindow)) {
            return false;
        }

        const method = getMethodHint(input, init);
        return router.canHandle(method, url.pathname);
    };

    const routeRequest = async (url, input, init, _targetWindow) => {
        const startedAt = globalThis.performance?.now?.() ?? Date.now();
        const traceId = nextTraceId();
        let method = 'GET';
        try {
            method = await getMethod(input, init);
            const body = await readRequestBody(input, init, router.bodyMode(method, url.pathname));
            const response = await router.handle({
                url,
                path: url.pathname,
                method,
                body,
                input,
                init,
                traceId,
            });

            const unsupported = `Unsupported endpoint: ${url.pathname}`;
            const finalResponse = response || jsonResponse({ error: unsupported }, 404, unsupported);
            finalResponse.headers.set(DEFAULT_TRACE_HEADER, traceId);
            const durationMs = (globalThis.performance?.now?.() ?? Date.now()) - startedAt;
            return finalResponse;
        } catch (error) {
            if (isAbortError(error)) {
                throw error;
            }

            const resolved = commandErrorResponse(error);
            const finalResponse = textResponse(resolved.body, resolved.status);
            finalResponse.headers.set(DEFAULT_TRACE_HEADER, traceId);
            const durationMs = (globalThis.performance?.now?.() ?? Date.now()) - startedAt;
            console.error('TauriTavern route handler failed', {
                traceId,
                method,
                path: url.pathname,
                durationMs,
                message: resolved.body,
                error,
            });
            return finalResponse;
        }
    };

    const interceptors = createInterceptors({
        originalFetch: window.fetch.bind(window),
        canHandleRequest,
        toUrl,
        routeRequest,
    });
    const downloadBridge = createDownloadBridge({
        deliverBlob,
        deliverRemoteFile,
        notifyDownloadResult: showExportSuccessToast,
        notifyDownloadError: showExportFailureToast,
        // Android WebView has no image context menu, so the bridge supplies that default action.
        confirmImageDownload: hostPlatform() === 'android' ? confirmImageDownload : null,
    });

    interceptors.patchFetch();
    interceptors.patchJQueryAjax();
    installJQueryDelegationPerf();
    downloadBridge.patchWindow();
    const runtimeCompat = (targetWindow) => {
        installDialogPolyfillCoverage(targetWindow);
        installJQueryDelegationPerf(targetWindow);
        if (isMobile) {
            installMobileRuntimeCompat(targetWindow);
        } else {
            installDesktopFullscreenShortcut(targetWindow);
        }
    };
    installSameOriginWindowPatches(interceptors, downloadBridge, {
        runtimeCompat,
    });
    if (isMobile) installMobileWindowOpenCompat();
    const readyPromise = Promise.all([
        initializeTauriIntegration(
            context,
            interceptors,
            downloadBridge,
            perfEnabled,
            perfReadyPromise,
            safePerfMark,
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

function installTavernHelperHostRuntime(hostAbi, api) {
    const bridge = api.tavernHelper;
    if (!bridge) return;
    bridge.setSettingsRevisionSyncHandler?.((transition, reconciledGlobals = null) => {
        const p = window.__tauritavernSettingsPersistence;
        if (typeof p?.reconcileNativeSettingsWrite === 'function') return p.reconcileNativeSettingsWrite(transition, reconciledGlobals);
        return (p?.advanceSettingsRevisionAfterNativeGlobalWrite ?? advanceSettingsRevisionAfterNativeGlobalWrite)(transition, reconciledGlobals);
    });
    const mountNativeRuntime = () => {
        let mountDisposed = false, disposeSucceeded = false;
        const detachForwardedEvents = attachForwardedTavernEvents({
            eventSource,
            eventTypes: event_types,
            emitEvent: (evt, ...args) => window.__tauritavernTavernHelper?.emitEvent(evt, ...args),
        });
        const scriptHost = Object.assign(document.createElement('div'), { id: 'tt-scoped-script-host' });
        scriptHost.setAttribute('aria-hidden', 'true');
        scriptHost.style.cssText = 'position:fixed;width:0;height:0;overflow:hidden;pointer-events:none;';
        document.body.append(scriptHost);
        let actionBar = null, barRoot = null, activeContextEpoch = 0, activeMirrorSeq = 0;
        const runtime = createScopedScriptRuntime({ container: scriptHost, bridge, subscribeScopeChanges: false });
        window.__tauritavernScopedScriptRuntime = runtime;
        hostAbi.services = { ...(hostAbi.services || {}), scopedScriptRuntime: runtime };
        const formSheld = document.getElementById('form_sheld');
        if (formSheld) {
            barRoot = document.getElementById('tt-script-action-bar-root') || Object.assign(document.createElement('div'), { id: 'tt-script-action-bar-root' });
            if (!barRoot.parentElement) formSheld.insertBefore(barRoot, document.getElementById('send_form') || formSheld.firstChild);
            void import('../../scripts/tauri/setting/dist/script-action-bar.bundle.js')
                .then((mod) => { if (!mountDisposed && barRoot) actionBar = mod.mountScriptActionBar(barRoot, runtime); })
                .catch((err) => console.warn('TauriTavern: Failed to mount ScriptActionBar:', err));
        }
        const buildContextAndFallback = (epoch) => {
            const st = window.SillyTavern?.getContext?.();
            let chatRef; try { chatRef = api.chat?.current?.ref?.(); } catch { chatRef = undefined; }
            return buildScopedRuntimeContextAndFallback({ st, chatRef, epoch });
        };
        const syncRuntime = async () => {
            const epoch = ++activeContextEpoch, { ctx, fallback } = buildContextAndFallback(epoch);
            await syncScopedRuntimeWithSnapshot({ bridge, runtime, ctx, fallback, epoch, isStale: () => mountDisposed || epoch !== activeContextEpoch });
        };
        const refreshMirror = async () => {
            const epoch = activeContextEpoch, seq = ++activeMirrorSeq, { ctx, fallback } = buildContextAndFallback(epoch);
            await refreshScopedRuntimeWithSnapshot({ bridge, runtime, ctx, fallback, epoch, isStale: () => mountDisposed || epoch !== activeContextEpoch || seq !== activeMirrorSeq });
        };
        const onSyncEvent = () => { void syncRuntime().catch((e) => console.warn('TauriTavern: scopedScriptRuntime sync failed:', e)); };
        const onMirrorEvent = () => { void refreshMirror().catch((e) => console.warn('TauriTavern: scopedScriptRuntime mirror refresh failed:', e)); };
        const syncEvents = [event_types.CHAT_CHANGED, event_types.CHARACTER_EDITED, event_types.OAI_PRESET_CHANGED_AFTER, event_types.SETTINGS_LOADED_AFTER];
        const mirrorEvents = [event_types.MESSAGE_RECEIVED, event_types.MESSAGE_SENT, event_types.MESSAGE_EDITED, event_types.MESSAGE_DELETED, event_types.MESSAGE_SWIPED, event_types.MESSAGE_UPDATED];
        for (const evt of syncEvents) eventSource.on(evt, onSyncEvent);
        for (const evt of mirrorEvents) eventSource.on(evt, onMirrorEvent);
        const unsubScopeChanged = bridge.onScriptScopeChanged?.(({ scope, ownerId }) => {
            void runtime.reconcileScope?.(scope, ownerId).catch((e) => console.warn('TauriTavern: script scope reconcile failed:', e));
        }) ?? (() => {});
        void syncRuntime().catch((e) => console.warn('TauriTavern: initial scopedScriptRuntime sync failed:', e));
        const doneSteps = new Set();
        return {
            dispose() {
                if (disposeSucceeded) return;
                mountDisposed = true;
                const errors = [];
                const run = (key, fn) => { if (doneSteps.has(key)) return; try { fn(); doneSteps.add(key); } catch (err) { errors.push(err); } };
                run('fwd', () => detachForwardedEvents());
                for (const evt of syncEvents) run(`s:${evt}`, () => eventSource.removeListener?.(evt, onSyncEvent));
                for (const evt of mirrorEvents) run(`m:${evt}`, () => eventSource.removeListener?.(evt, onMirrorEvent));
                run('scope', () => unsubScopeChanged()); run('runtime', () => runtime.dispose());
                run('bar', () => { actionBar?.unmount(); actionBar = null; }); run('barRoot', () => { barRoot?.remove(); barRoot = null; }); run('host', () => scriptHost.remove());
                run('win', () => { if (window.__tauritavernScopedScriptRuntime === runtime) delete window.__tauritavernScopedScriptRuntime; });
                run('svc', () => { if (hostAbi.services?.scopedScriptRuntime === runtime) hostAbi.services = { ...hostAbi.services, scopedScriptRuntime: null }; });
                if (errors.length === 1) throw errors[0];
                if (errors.length > 1) throw new AggregateError(errors, 'TauriTavern: TavernHelper host runtime teardown failed');
                disposeSucceeded = true;
            },
        };
    };
    const controller = createTavernHelperHostRuntimeController({ eventSource, eventTypes: event_types, resolveGateState: () => resolveScopedScriptRuntimeGateState(), mountNativeRuntime, registerReconciler: registerScopedScriptRuntimeReconciler });
    controller.install();
    window.addEventListener('beforeunload', () => { void controller.dispose().catch(() => {}); }, { once: true });
}
