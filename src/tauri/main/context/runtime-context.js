// @ts-check

/** @type {import('./types.js').TauriMainContext | null} */
let activeHostContext = null;

/**
 * Registers the singleton bootstrapped `TauriMainContext` so typed IPC modules
 * share the exact same `InvokeBroker`, character cache, and upload staging service.
 *
 * @param {import('./types.js').TauriMainContext | null} context
 */
export function setActiveHostContext(context) {
    activeHostContext = context;
}

/**
 * Returns the bootstrapped `TauriMainContext`, or `null` in isolated unit tests.
 * @returns {import('./types.js').TauriMainContext | null}
 */
export function getActiveHostContext() {
    return activeHostContext;
}
