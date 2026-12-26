/**
 * Runs at most one task at a time and coalesces requests received while it is
 * running into one final rerun against the latest state.
 *
 * @param {() => Promise<void>} task
 * @param {(error: unknown) => void} [onError]
 * @param {() => Promise<boolean>} [waitUntilReady] Requests during this wait are covered by the upcoming task.
 * @returns {() => void}
 */
export function createLatestTaskScheduler(task, onError = console.error, waitUntilReady) {
    let running = false;
    let pending = false;

    async function drain() {
        running = true;
        try {
            do {
                pending = false;
                try {
                    if (waitUntilReady) {
                        if (!await waitUntilReady()) continue;
                        // Only requests received after the task starts need another pass.
                        pending = false;
                    }
                    await task();
                } catch (error) {
                    onError(error);
                }
            } while (pending);
        } finally {
            running = false;
        }
    }

    return function scheduleLatest() {
        if (running) {
            pending = true;
            return;
        }

        void drain();
    };
}
