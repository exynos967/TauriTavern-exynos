// @ts-check

import { DYNAMIC_THEME_CHANGED_EVENT } from '../../../../tauri/main/services/dynamic-theme/constants.js';

export const PAGE_PROXY_MESSAGES = Object.freeze({
    after_restart: 'Images and scripts on the page use the new proxy setting after a restart.',
    unsupported_proxy: 'Images and scripts on the page cannot use this proxy and stay on the system network settings.',
    after_restart_unsupported_proxy: 'Images and scripts on the page cannot use this proxy. They keep using the proxy from startup until a restart, then fall back to the system network settings.',
    unsupported_system: 'Using the proxy for images and scripts on the page requires macOS 14 or iOS 17 and later. For now, only backend connections use it.',
    apply_failed: 'Request proxy settings were saved for backend connections, but applying them to the page failed. The page keeps its current network settings for now; try saving again or restart.',
});

/**
 * @param {string} pageProxy
 * @param {{
 *   info: (message: string) => void,
 *   warning: (message: string) => void,
 * }} notifier
 * @param {(text: string) => string} tr
 */
export function notifyPageProxyStatus(pageProxy, notifier, tr) {
    if (pageProxy === 'after_restart') {
        notifier.info(tr(PAGE_PROXY_MESSAGES.after_restart));
    } else if (pageProxy === 'unsupported_proxy') {
        notifier.warning(tr(PAGE_PROXY_MESSAGES.unsupported_proxy));
    } else if (pageProxy === 'after_restart_unsupported_proxy') {
        notifier.warning(tr(PAGE_PROXY_MESSAGES.after_restart_unsupported_proxy));
    } else if (pageProxy === 'unsupported_system') {
        notifier.warning(tr(PAGE_PROXY_MESSAGES.unsupported_system));
    } else if (pageProxy === 'apply_failed') {
        notifier.warning(tr(PAGE_PROXY_MESSAGES.apply_failed));
    }
}

/**
 * Persists a request proxy update and advances `stored.requestProxy` whenever the backend
 * command succeeds (including partial statuses such as `apply_failed` or
 * `after_restart_unsupported_proxy`), leaving `stored` unchanged on cancellation or error.
 *
 * @template {{ requestProxy: unknown }} TStored
 * @template TNextProxy
 * @param {TStored} stored
 * @param {TNextProxy} nextRequestProxy
 * @param {{
 *   invokeSetRequestProxy: (settings: TNextProxy) => Promise<string>,
 *   notifier: { info: (message: string) => void, warning: (message: string) => void },
 *   tr: (text: string) => string,
 *   isCancelled: (error: unknown) => boolean,
 * }} deps
 * @returns {Promise<{ saved: boolean, stored: TStored }>}
 */
export async function commitRequestProxyUpdate(stored, nextRequestProxy, deps) {
    try {
        const pageProxy = await deps.invokeSetRequestProxy(nextRequestProxy);
        notifyPageProxyStatus(pageProxy, deps.notifier, deps.tr);
        return {
            saved: true,
            stored: { ...stored, requestProxy: nextRequestProxy },
        };
    } catch (error) {
        if (deps.isCancelled(error)) {
            return { saved: false, stored };
        }
        throw error;
    }
}

/**
 * @param {ReturnType<import('./settings-patch.js').buildTauriTavernSettingsUpdate>} update
 * @param {Record<string, any>} updatedSettings
 */
export function applyTauriTavernSettingsUpdateEffects(update, updatedSettings) {
    const { changes } = update;

    if (changes.dynamicTheme) {
        window.dispatchEvent(new CustomEvent(DYNAMIC_THEME_CHANGED_EVENT, {
            detail: updatedSettings.dynamic_theme,
        }));
    }

    if (
        changes.chatVirtualizationEnabled
        || changes.coldSwipesEnabled
        || changes.codeMirrorEditorEnabled
        || changes.avatarPersonaOriginalImagesEnabled
    ) {
        window.location.reload();
    }
}
