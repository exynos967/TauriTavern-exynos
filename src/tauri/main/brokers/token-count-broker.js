const DEFAULT_FLUSH_INTERVAL_MS = 0;
const DEFAULT_MAX_BATCH_REQUESTS = 50;

function normalizeModel(model) {
    return String(model || '').trim();
}

function estimateCjkCount(text) {
    const match = String(text || '').match(/[\u3040-\u30ff\u3400-\u4dbf\u4e00-\u9fff\uac00-\ud7af]/g);
    return match ? match.length : 0;
}

export function estimateTokenCount(text) {
    const input = String(text || '');
    if (!input) {
        return 0;
    }

    const cjk = estimateCjkCount(input);
    const other = input.length - cjk;
    return Math.max(0, Math.ceil(cjk + other / 4));
}

export function createTokenCountBroker(options) {
    const context = options?.context;
    if (!context || typeof context.safeInvoke !== 'function') {
        throw new Error('TokenCountBroker requires context.safeInvoke');
    }

    const flushIntervalMs = Number.isFinite(options?.flushIntervalMs)
        ? Math.max(0, Math.floor(options.flushIntervalMs))
        : DEFAULT_FLUSH_INTERVAL_MS;
    const maxBatchRequests = Number.isFinite(options?.maxBatchRequests)
        ? Math.max(1, Math.floor(options.maxBatchRequests))
        : DEFAULT_MAX_BATCH_REQUESTS;

    const states = new Map();

    function getState(model) {
        const key = normalizeModel(model);
        const existing = states.get(key);
        if (existing) {
            return existing;
        }

        const state = {
            model: key,
            queue: [],
            timer: null,
            microtaskScheduled: false,
            inFlight: Promise.resolve(),
        };
        states.set(key, state);
        return state;
    }

    function scheduleFlush(state) {
        if (flushIntervalMs === 0) {
            if (state.microtaskScheduled) {
                return;
            }
            state.microtaskScheduled = true;
            queueMicrotask(() => {
                state.microtaskScheduled = false;
                void flush(state);
            });
            return;
        }

        if (state.timer) {
            return;
        }

        state.timer = setTimeout(() => {
            void flush(state);
        }, flushIntervalMs);
    }

    async function runBatch(state, items) {
        const requests = [];
        for (const item of items) {
            for (const request of item.requests) {
                requests.push(request);
            }
        }
        const dto = {
            model: state.model,
            requests,
        };

        const result = await context.safeInvoke('count_openai_tokens_batch', { dto });
        const tokenCounts = Array.isArray(result?.token_counts) ? result.token_counts : [];
        const hasFallback = Object.prototype.hasOwnProperty.call(result || {}, 'fallback');

        let offset = 0;
        for (const item of items) {
            const length = item.requests.length;
            const slice = tokenCounts.slice(offset, offset + length);
            offset += length;
            if (item.mode === 'single') {
                item.resolve(slice[0]);
            } else {
                const response = { token_counts: slice };
                if (hasFallback) {
                    response.fallback = result.fallback;
                }
                item.resolve(response);
            }
        }
    }

    async function flush(state) {
        if (state.timer) {
            clearTimeout(state.timer);
            state.timer = null;
        }

        if (state.queue.length === 0) {
            return;
        }

        const items = [];
        let requestCount = 0;
        while (state.queue.length > 0) {
            const next = state.queue[0];
            if (items.length > 0 && requestCount + next.requests.length > maxBatchRequests) {
                break;
            }
            items.push(state.queue.shift());
            requestCount += next.requests.length;
            if (requestCount >= maxBatchRequests) {
                break;
            }
        }

        if (state.queue.length > 0) {
            scheduleFlush(state);
        }

        state.inFlight = state.inFlight.finally(async () => {
            try {
                await runBatch(state, items);
            } catch (error) {
                for (const item of items) {
                    item.reject(error);
                }
            }
        });

        await state.inFlight;
    }

    function queuedRequestCount(state) {
        let total = 0;
        for (const item of state.queue) {
            total += item.requests.length;
        }
        return total;
    }

    return {
        async count({ model, messages }) {
            const state = getState(model);

            const promise = new Promise((resolve, reject) => {
                state.queue.push({ mode: 'single', requests: [{ messages }], resolve, reject });
            });

            if (queuedRequestCount(state) >= maxBatchRequests) {
                void flush(state);
                return promise;
            }

            scheduleFlush(state);
            return promise;
        },

        async countBatch({ model, requests }) {
            if (!Array.isArray(requests) || requests.length === 0) {
                return context.safeInvoke('count_openai_tokens_batch', {
                    dto: { model: normalizeModel(model), requests: [] },
                });
            }

            const state = getState(model);

            const promise = new Promise((resolve, reject) => {
                state.queue.push({ mode: 'batch', requests, resolve, reject });
            });

            if (queuedRequestCount(state) >= maxBatchRequests) {
                void flush(state);
                return promise;
            }

            scheduleFlush(state);
            return promise;
        },
    };
}
