// @ts-check

/** @type {Record<string, any> | null} */
let activeScriptRuntime = null;

/**
 * Registers the live runtime bridge owned by `src/script.js` (getter/setter accessors
 * over shared mutable state + core host callbacks) so extracted `src/scripts/core/*`
 * modules avoid circular ESM imports back into `src/script.js`.
 *
 * @param {Record<string, any>} runtime
 */
export function registerScriptRuntime(runtime) {
    activeScriptRuntime = runtime;
}

/**
 * Returns the live `src/script.js` runtime bridge.
 * @returns {Record<string, any>}
 */
export function getScriptRuntime() {
    if (!activeScriptRuntime) {
        throw new Error('script-runtime: registerScriptRuntime() has not been called');
    }
    return activeScriptRuntime;
}
