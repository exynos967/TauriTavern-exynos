// @ts-check

import { invoke } from '../../tauri-bridge.js';

/**
 * Returns the host `InvokeBroker`-backed `safeInvoke` when bootstrapped,
 * falling back to direct `tauri-bridge.js` `invoke` in isolated unit tests.
 *
 * @param {string} command
 * @param {Record<string, any>} [args]
 * @param {Record<string, any>} [options]
 * @returns {Promise<any>}
 */
export function hostInvoke(command, args, options) {
    const safeInvoke = typeof window !== 'undefined'
        ? /** @type {any} */ (window).__TAURITAVERN__?.invoke?.safeInvoke
        : null;
    if (typeof safeInvoke === 'function') {
        return safeInvoke(command, args, options);
    }
    return invoke(command, args, options);
}

/**
 * Invalidates a cached `InvokeBroker` command entry if the host broker is active.
 * @param {string} command
 * @param {Record<string, any>} [args]
 */
export function hostInvalidate(command, args) {
    const invalidate = typeof window !== 'undefined'
        ? /** @type {any} */ (window).__TAURITAVERN__?.invoke?.invalidate
        : null;
    if (typeof invalidate === 'function') {
        invalidate(command, args);
    }
}

/**
 * Invalidates all cached `InvokeBroker` entries for a command if the host broker is active.
 * @param {string} command
 */
export function hostInvalidateAll(command) {
    const invalidateAll = typeof window !== 'undefined'
        ? /** @type {any} */ (window).__TAURITAVERN__?.invoke?.invalidateAll
        : null;
    if (typeof invalidateAll === 'function') {
        invalidateAll(command);
    }
}

/**
 * Returns the host `InvokeBroker` instance when bootstrapped, or `null`.
 * @returns {any}
 */
export function getHostInvokeBroker() {
    if (typeof window === 'undefined') {
        return null;
    }
    return /** @type {any} */ (window).__TAURITAVERN__?.invoke?.broker ?? null;
}
