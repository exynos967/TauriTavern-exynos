function normalizeCommand(command) {
    return String(command || '').trim();
}

function withTimeout(promise, timeoutMs, createError) {
    const timeout = Math.max(0, Math.floor(Number(timeoutMs) || 0));
    if (!timeout) {
        return promise;
    }

    let timer = null;
    const timeoutPromise = new Promise((_, reject) => {
        timer = setTimeout(() => {
            reject(typeof createError === 'function' ? createError() : new Error('InvokeBroker: timed out'));
        }, timeout);
    });

    return Promise.race([
        Promise.resolve(promise).finally(() => {
            if (timer) {
                clearTimeout(timer);
                timer = null;
            }
        }),
        timeoutPromise,
    ]);
}

function createConcurrencyLimiter(maxConcurrent) {
    const max = Math.max(1, Number(maxConcurrent) || 1);
    let active = 0;
    const queue = [];

    const acquire = () => new Promise((resolve) => {
        if (active < max) {
            active += 1;
            resolve();
            return;
        }
        queue.push(resolve);
    });

    const release = () => {
        active = Math.max(0, active - 1);
        const next = queue.shift();
        if (next) {
            active += 1;
            next();
        }
    };

    const run = async (fn) => {
        await acquire();
        try {
            return await fn();
        } finally {
            release();
        }
    };

    const stats = () => ({
        max,
        active,
        queued: queue.length,
    });

    return { run, stats };
}

const defaultNow = () => Date.now();

function createDedupeState({ key, cacheTtlMs = 0, cacheLimit = 0, maxConcurrent = 0 } = {}, now, isRealClock = true) {
    const inFlight = new Map();
    const cache = new Map();
    const epochs = new Map();
    const limiter = maxConcurrent > 0 ? createConcurrencyLimiter(maxConcurrent) : null;

    const ttl = Math.max(0, Math.floor(cacheTtlMs || 0));
    const limit = Math.max(0, Math.floor(cacheLimit || 0));

    const keyFn = typeof key === 'function' ? key : () => '';

    const MAX_TIMEOUT_MS = 2_147_483_647;
    /** @type {ReturnType<typeof setTimeout> | null} */
    let sweepTimer = null;
    /** @type {number | null} */
    let sweepScheduledAt = null;
    let consecutiveZeroAdvance = 0;

    const clearSweepTimer = () => {
        if (sweepTimer !== null) {
            clearTimeout(sweepTimer);
            sweepTimer = null;
            sweepScheduledAt = null;
        }
    };

    const scheduleSweep = () => {
        clearSweepTimer();
        if (ttl <= 0 || cache.size === 0) {
            return;
        }
        const current = now();
        let earliestExpiresAt = Infinity;
        for (const [entryKey, entry] of cache.entries()) {
            if (entry.expiresAt <= current) {
                cache.delete(entryKey);
            } else if (entry.expiresAt < earliestExpiresAt) {
                earliestExpiresAt = entry.expiresAt;
            }
        }
        if (cache.size === 0 || !Number.isFinite(earliestExpiresAt)) {
            return;
        }
        const delayMs = Math.min(MAX_TIMEOUT_MS, Math.max(1, earliestExpiresAt - current));
        sweepScheduledAt = current;
        sweepTimer = setTimeout(() => {
            const firedAt = now();
            const armedAt = sweepScheduledAt;
            sweepTimer = null;
            sweepScheduledAt = null;
            let remaining = 0;
            for (const [entryKey, entry] of cache.entries()) {
                if (entry.expiresAt <= firedAt) {
                    cache.delete(entryKey);
                } else {
                    remaining += 1;
                }
            }
            const clockAdvanced = armedAt !== null && firedAt > armedAt;
            if (clockAdvanced) {
                consecutiveZeroAdvance = 0;
            } else {
                consecutiveZeroAdvance += 1;
            }
            // Re-arm when clock advanced, or up to 2 bounded retries under real wall clock for sub-ms timer jitter.
            if (remaining > 0 && (clockAdvanced || (isRealClock && consecutiveZeroAdvance <= 2))) {
                scheduleSweep();
            }
        }, delayMs);
        if (typeof sweepTimer === 'object' && sweepTimer !== null && typeof sweepTimer.unref === 'function') {
            sweepTimer.unref();
        }
    };

    const bumpEpoch = (k) => {
        epochs.set(k, (epochs.get(k) || 0) + 1);
    };

    const getEpoch = (k) => epochs.get(k) || 0;

    const readCache = (k) => {
        if (ttl <= 0) {
            return null;
        }
        const entry = cache.get(k);
        if (!entry) {
            return null;
        }
        if (entry.expiresAt <= now()) {
            cache.delete(k);
            if (cache.size === 0) {
                clearSweepTimer();
            }
            return null;
        }
        cache.delete(k);
        cache.set(k, entry);
        return entry.value;
    };

    const writeCache = (k, value, epoch) => {
        if (ttl <= 0) {
            return;
        }
        if (getEpoch(k) !== epoch) {
            return;
        }
        cache.delete(k);
        cache.set(k, { value, expiresAt: now() + ttl });
        while (limit > 0 && cache.size > limit) {
            const oldestKey = cache.keys().next().value;
            cache.delete(oldestKey);
        }
        consecutiveZeroAdvance = 0;
        scheduleSweep();
    };

    const invalidate = (k) => {
        bumpEpoch(k);
        cache.delete(k);
        inFlight.delete(k);
        consecutiveZeroAdvance = 0;
        if (cache.size === 0) {
            clearSweepTimer();
        } else {
            scheduleSweep();
        }
    };

    const invalidateAll = () => {
        clearSweepTimer();
        consecutiveZeroAdvance = 0;
        const keys = new Set([...cache.keys(), ...inFlight.keys()]);
        for (const k of keys) {
            bumpEpoch(k);
        }
        cache.clear();
        inFlight.clear();
    };

    return {
        keyFn,
        inFlight,
        readCache,
        writeCache,
        invalidate,
        invalidateAll,
        getEpoch,
        limiter,
    };
}

/**
 * @typedef {(command: string, args?: any) => Promise<any>} InvokeTransport
 * @typedef {{
 *   kind: 'dedupe';
 *   key?: ((args: any) => string | null | undefined) | undefined;
 *   cacheTtlMs?: number | undefined;
 *   cacheLimit?: number | undefined;
 *   maxConcurrent?: number | undefined;
 *   timeoutMs?: number | undefined;
 * }} DedupePolicy
 * @typedef {DedupePolicy} InvokePolicy
 */

/**
 * @param {{
 *   transport: InvokeTransport;
 *   policies?: Record<string, InvokePolicy> | undefined;
 *   now?: (() => number) | undefined;
 * }} options
 */
export function createInvokeBroker({ transport, policies = {}, now = defaultNow } = {}) {
    if (typeof transport !== 'function') {
        throw new Error('InvokeBroker requires a transport(command, args) function');
    }
    const isRealClock = now === defaultNow;

    const policyByCommand = new Map(Object.entries(policies).map(([command, policy]) => [
        normalizeCommand(command),
        policy,
    ]));
    const stateByCommand = new Map();
    const statsByCommand = new Map();

    const getPolicy = (command) => policyByCommand.get(normalizeCommand(command)) || null;

    const getStatsEntry = (command) => {
        const key = normalizeCommand(command);
        const existing = statsByCommand.get(key);
        if (existing) {
            return existing;
        }
        const created = {
            invokes: 0,
            transportInvokes: 0,
            cacheHits: 0,
            dedupeHits: 0,
        };
        statsByCommand.set(key, created);
        return created;
    };

    const transportWithStats = async (command, args) => {
        getStatsEntry(command).transportInvokes += 1;
        return transport(command, args);
    };

    const getState = (command, policy) => {
        const key = normalizeCommand(command);
        const existing = stateByCommand.get(key);
        if (existing) {
            return existing;
        }

        const state = policy?.kind === 'dedupe' ? createDedupeState(policy, now, isRealClock) : null;

        stateByCommand.set(key, state);
        return state;
    };

    const invoke = async (command, args = {}) => {
        const normalizedCommand = normalizeCommand(command);
        if (!normalizedCommand) {
            throw new Error('InvokeBroker: command is required');
        }

        getStatsEntry(normalizedCommand).invokes += 1;
        const policy = getPolicy(normalizedCommand);
        if (!policy) {
            return transportWithStats(normalizedCommand, args);
        }

        if (policy.kind === 'dedupe') {
            const state = getState(normalizedCommand, policy);
            const key = state.keyFn(args);
            if (key === null || key === undefined) {
                return transportWithStats(normalizedCommand, args);
            }

            const cached = state.readCache(key);
            if (cached !== null) {
                getStatsEntry(normalizedCommand).cacheHits += 1;
                return cached;
            }

            const inflight = state.inFlight.get(key);
            if (inflight) {
                getStatsEntry(normalizedCommand).dedupeHits += 1;
                return withTimeout(inflight, policy.timeoutMs, () => {
                    const error = new Error(`InvokeBroker timed out: ${normalizedCommand}`);
                    error.name = 'InvokeBrokerTimeoutError';
                    return error;
                });
            }

            const epoch = state.getEpoch(key);
            const run = async () => transportWithStats(normalizedCommand, args);
            const task = state.limiter ? () => state.limiter.run(run) : run;
            const promise = task()
                .then((result) => {
                    state.writeCache(key, result, epoch);
                    return result;
                })
                .finally(() => {
                    if (state.inFlight.get(key) === promise) {
                        state.inFlight.delete(key);
                    }
                });

            state.inFlight.set(key, promise);
            return withTimeout(promise, policy.timeoutMs, () => {
                const error = new Error(`InvokeBroker timed out: ${normalizedCommand}`);
                error.name = 'InvokeBrokerTimeoutError';
                return error;
            });
        }

        return transportWithStats(normalizedCommand, args);
    };

    const invalidate = (command, args) => {
        const normalizedCommand = normalizeCommand(command);
        const policy = getPolicy(normalizedCommand);
        if (!policy || policy.kind !== 'dedupe') {
            return;
        }
        const state = getState(normalizedCommand, policy);
        if (args === undefined) {
            const key = state.keyFn(undefined);
            if (key === null || key === undefined) {
                state.invalidateAll();
                return;
            }
            state.invalidate(key);
            return;
        }
        const key = state.keyFn(args);
        if (key === null || key === undefined) {
            return;
        }
        state.invalidate(key);
    };

    const invalidateAll = (command) => {
        const normalizedCommand = normalizeCommand(command);
        const policy = getPolicy(normalizedCommand);
        if (!policy || policy.kind !== 'dedupe') {
            return;
        }
        const state = getState(normalizedCommand, policy);
        state.invalidateAll();
    };

    const prime = (command, args, value) => {
        const normalizedCommand = normalizeCommand(command);
        const policy = getPolicy(normalizedCommand);
        if (!policy || policy.kind !== 'dedupe' || !(Number(policy.cacheTtlMs) > 0)) return;
        const state = getState(normalizedCommand, policy);
        const key = state.keyFn(args);
        if (key === null || key === undefined || key === '') return;
        state.writeCache(key, value, state.getEpoch(key));
    };

    // Retained as no-op lifecycle hooks for the host Public Contract.
    /** @param {string} [_command] */
    const flush = async (_command) => {};
    const flushAll = async () => {};

    const getStats = () => Object.fromEntries([...statsByCommand.entries()].map(([key, entry]) => [
        key,
        { ...entry },
    ]));

    return {
        invoke,
        invalidate,
        invalidateAll,
        prime,
        flush,
        flushAll,
        getStats,
    };
}
