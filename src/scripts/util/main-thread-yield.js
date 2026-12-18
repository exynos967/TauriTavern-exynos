// @ts-check

const DEFAULT_FRAME_BUDGET_MS = 12;

let burstStart = 0;
/** @type {ReturnType<typeof setTimeout> | null} */
let burstResetTimer = null;

function clearBurstWindow() {
    if (burstResetTimer !== null) {
        clearTimeout(burstResetTimer);
        burstResetTimer = null;
    }
    burstStart = 0;
}

/**
 * @param {number} now
 */
function armBurstWindow(now) {
    if (burstResetTimer !== null) {
        return;
    }
    burstStart = now;
    burstResetTimer = setTimeout(() => {
        burstResetTimer = null;
        burstStart = 0;
    }, 0);
    if (typeof /** @type {any} */ (burstResetTimer)?.unref === 'function') {
        /** @type {any} */ (burstResetTimer).unref();
    }
}

/**
 * Yields control back to the browser event loop so pending user interactions
 * (such as clicking the extensions wand menu) and paints are not starved by
 * back-to-back synchronous/microtask work.
 * @returns {Promise<void>}
 */
export function yieldToMain() {
    const schedulerApi = /** @type {{ scheduler?: { yield?: () => Promise<void> } }} */ (/** @type {unknown} */ (globalThis)).scheduler;
    if (typeof schedulerApi?.yield === 'function') {
        return schedulerApi.yield();
    }
    return new Promise((resolve) => {
        setTimeout(resolve, 0);
    });
}

/**
 * Yields only when discrete user input is waiting or continuous work in the
 * current event-loop turn has reached the frame budget.
 * @param {number} [budgetMs=12]
 * @returns {Promise<void>}
 */
export async function yieldIfNeeded(budgetMs = DEFAULT_FRAME_BUDGET_MS) {
    const scheduling = /** @type {{ scheduling?: { isInputPending?: () => boolean } } | undefined} */ (/** @type {unknown} */ (globalThis.navigator))?.scheduling;
    const inputPending = typeof scheduling?.isInputPending === 'function' && scheduling.isInputPending();
    const now = performance.now();
    armBurstWindow(now);

    if (!inputPending && (now - burstStart) < budgetMs) {
        return;
    }

    clearBurstWindow();
    await yieldToMain();
    armBurstWindow(performance.now());
}
