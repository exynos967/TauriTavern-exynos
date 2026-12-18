// @ts-check

export const DEFAULT_FRAME_BUDGET_MS = 12;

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

function isInputPending() {
    const scheduling = /** @type {{ scheduling?: { isInputPending?: () => boolean } } | undefined} */ (/** @type {unknown} */ (globalThis.navigator))?.scheduling;
    return typeof scheduling?.isInputPending === 'function' && scheduling.isInputPending();
}

/**
 * Starts tracking continuous synchronous/microtask work from the current call site within
 * the active macrotask turn. Once the event loop turns over (for example while awaiting
 * async I/O), the reset timer clears the window so parked I/O wait time is not miscounted
 * as continuous CPU work.
 *
 * Boundary: JavaScript cannot observe when an opaque `async` callback resumes in a fresh
 * macrotask turn after an internal `await`. Synchronous work performed after such a resume
 * is outside the cleared window (though `isInputPending()` still yields if user input
 * arrived); heavy post-`await` loops should call `trackMacrotaskBurst()` or `yieldIfNeeded()`
 * at their own computation entry points.
 * @param {number} [now=performance.now()]
 */
export function trackMacrotaskBurst(now = performance.now()) {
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
 * Yields control back to the browser event loop via a full macrotask turn so
 * pending user interactions, browser paints (`requestAnimationFrame`), and queued
 * UI timers are not starved by back-to-back synchronous/microtask work.
 * @returns {Promise<void>}
 */
export function yieldToMain() {
    clearBurstWindow();
    return new Promise((resolve) => {
        setTimeout(resolve, 0);
    });
}

/**
 * Reports whether the active tracked burst has reached `budgetMs` (or discrete input is
 * pending) without the event loop having turned over since `trackMacrotaskBurst()`.
 * Returns a yield promise only when a macrotask yield is needed, keeping fast paths
 * synchronous with zero extra microtasks.
 * @param {number} [budgetMs=DEFAULT_FRAME_BUDGET_MS]
 * @returns {Promise<void> | null}
 */
export function maybeYieldActiveBurst(budgetMs = DEFAULT_FRAME_BUDGET_MS) {
    if (!isInputPending() && (burstResetTimer === null || (performance.now() - burstStart) < budgetMs)) {
        return null;
    }

    return yieldToMain();
}

/**
 * Yields only when discrete user input is waiting or continuous work in the
 * current event-loop turn has reached the frame budget.
 * @param {number} [budgetMs=DEFAULT_FRAME_BUDGET_MS]
 * @returns {Promise<void>}
 */
export async function yieldIfNeeded(budgetMs = DEFAULT_FRAME_BUDGET_MS) {
    trackMacrotaskBurst(performance.now());
    const pendingYield = maybeYieldActiveBurst(budgetMs);
    if (pendingYield) {
        await pendingYield;
        trackMacrotaskBurst(performance.now());
    }
}
