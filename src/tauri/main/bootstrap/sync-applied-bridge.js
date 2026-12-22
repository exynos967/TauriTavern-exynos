// @ts-check

import { listen as tauriListen } from '../../../tauri-bridge.js';
import {
    SYNC_APPLIED_KNOWN_SCOPES,
    resolveSyncAppliedInvalidatedCommands,
} from '../kernel/invokes/invoke-policies.js';

export const TAURI_SYNC_APPLIED_EVENT = 'sync:applied';
export const FRONTEND_SYNC_APPLIED_EVENT = 'tauritavern:sync-applied';
export const SYNC_APPLIED_QUEUE_KEY = '__TAURITAVERN_SYNC_APPLIED_QUEUE__';
export const SYNC_APPLIED_READY_KEY = '__TAURITAVERN_SYNC_APPLIED_CONSUMER_READY__';
const MAX_SYNC_APPLIED_QUEUE_SIZE = 32;

/**
 * @typedef {import('../kernel/invokes/tauri-commands.js').TauriInvokeCommand} TauriInvokeCommand
 * @typedef {{
 *   reason: string;
 *   datasetIds: string[];
 *   allDatasets: boolean;
 *   scopes: string[];
 *   appliedAtMs: number;
 * }} SyncAppliedPayload
 * @typedef {{
 *   __TAURITAVERN_SYNC_APPLIED_QUEUE__?: SyncAppliedPayload[];
 *   __TAURITAVERN_SYNC_APPLIED_CONSUMER_READY__?: boolean;
 *   CustomEvent?: typeof CustomEvent | undefined;
 *   addEventListener: (type: string, listener: (event: any) => void) => void;
 *   removeEventListener: (type: string, listener: (event: any) => void) => void;
 *   dispatchEvent: (event: any) => boolean | void;
 * }} SyncAppliedWindow
 */

/**
 * @param {unknown} value
 * @returns {{ items: string[]; hasInvalidEntry: boolean }}
 */
function normalizeStringList(value) {
    if (!Array.isArray(value)) {
        return { items: [], hasInvalidEntry: false };
    }

    /** @type {Set<string>} */
    const unique = new Set();
    let hasInvalidEntry = false;

    for (const entry of value) {
        if (typeof entry !== 'string') {
            hasInvalidEntry = true;
            continue;
        }
        const trimmed = entry.trim();
        if (!trimmed) {
            hasInvalidEntry = true;
            continue;
        }
        unique.add(trimmed);
    }

    return { items: Array.from(unique), hasInvalidEntry };
}

/**
 * Validates and normalizes a raw `sync:applied` Tauri event payload.
 *
 * @param {unknown} payload
 * @returns {SyncAppliedPayload | null}
 */
export function normalizeSyncAppliedPayload(payload) {
    if (!payload || typeof payload !== 'object' || Array.isArray(payload)) {
        return null;
    }

    const raw = /** @type {Record<string, unknown>} */ (payload);
    const reason = typeof raw.reason === 'string' ? raw.reason.trim() : '';
    const datasetResult = normalizeStringList(raw.datasetIds);
    const scopeResult = normalizeStringList(raw.scopes);
    const allDatasets = raw.allDatasets === true || scopeResult.hasInvalidEntry;

    if (!reason && !allDatasets && scopeResult.items.length === 0 && datasetResult.items.length === 0) {
        return null;
    }

    const appliedAtMs = typeof raw.appliedAtMs === 'number' && Number.isFinite(raw.appliedAtMs)
        ? raw.appliedAtMs
        : 0;

    return {
        reason: reason || 'unknown',
        datasetIds: datasetResult.items,
        allDatasets,
        scopes: scopeResult.items,
        appliedAtMs,
    };
}

/**
 * Coalesces two normalized `sync:applied` events into a single combined pass.
 *
 * @param {SyncAppliedPayload} first
 * @param {SyncAppliedPayload} second
 * @returns {SyncAppliedPayload}
 */
export function mergeSyncAppliedPayloads(first, second) {
    const datasetIds = Array.from(new Set([...first.datasetIds, ...second.datasetIds]));
    const scopes = Array.from(new Set([...first.scopes, ...second.scopes]));
    const allDatasets = Boolean(
        first.allDatasets
        || second.allDatasets
        || first.scopes.length === 0
        || second.scopes.length === 0,
    );

    return {
        reason: second.reason || first.reason,
        datasetIds,
        allDatasets,
        scopes,
        appliedAtMs: Math.max(first.appliedAtMs, second.appliedAtMs),
    };
}

/**
 * @param {SyncAppliedPayload} payload
 * @returns {boolean}
 */
function shouldInvalidateCharacterCache(payload) {
    if (payload.allDatasets || payload.scopes.length === 0) {
        return true;
    }

    for (const scope of payload.scopes) {
        if (scope === 'characters' || !SYNC_APPLIED_KNOWN_SCOPES.has(scope)) {
            return true;
        }
    }

    return false;
}

/**
 * Creates a pure, testable dispatcher that immediately busts host invoke caches
 * and forwards (or queues) normalized `sync:applied` events for the frontend consumer.
 *
 * @param {{
 *   invalidateInvokeAll: (command: TauriInvokeCommand) => void;
 *   invalidateCharacterCache?: (() => void) | undefined;
 *   targetWindow?: SyncAppliedWindow | undefined;
 * }} deps
 * @returns {(payload: unknown) => SyncAppliedPayload | null}
 */
export function createSyncAppliedDispatcher({
    invalidateInvokeAll,
    invalidateCharacterCache,
    targetWindow = /** @type {SyncAppliedWindow} */ (window),
}) {
    return function dispatchSyncApplied(payload) {
        const normalized = normalizeSyncAppliedPayload(payload);
        if (!normalized) {
            return null;
        }

        const invalidatedCommands = resolveSyncAppliedInvalidatedCommands(normalized);
        for (const command of invalidatedCommands) {
            invalidateInvokeAll(command);
        }

        if (typeof invalidateCharacterCache === 'function' && shouldInvalidateCharacterCache(normalized)) {
            invalidateCharacterCache();
        }

        if (targetWindow[SYNC_APPLIED_READY_KEY]) {
            const EventCtor = targetWindow.CustomEvent ?? globalThis.CustomEvent;
            const event = typeof EventCtor === 'function'
                ? new EventCtor(FRONTEND_SYNC_APPLIED_EVENT, { detail: normalized })
                : { type: FRONTEND_SYNC_APPLIED_EVENT, detail: normalized };
            targetWindow.dispatchEvent(event);
            return normalized;
        }

        const queued = Array.isArray(targetWindow[SYNC_APPLIED_QUEUE_KEY])
            ? targetWindow[SYNC_APPLIED_QUEUE_KEY]
            : [];
        if (queued.length >= MAX_SYNC_APPLIED_QUEUE_SIZE) {
            const lastIndex = queued.length - 1;
            const tail = queued[lastIndex];
            queued[lastIndex] = tail ? mergeSyncAppliedPayloads(tail, normalized) : normalized;
        } else {
            queued.push(normalized);
        }
        targetWindow[SYNC_APPLIED_QUEUE_KEY] = queued;

        return normalized;
    };
}

/**
 * Installs the Tauri `sync:applied` host event listener during bootstrap.
 *
 * @param {Pick<import('../context/types.js').TauriMainContext, 'invalidateInvokeAll'> & {
 *   invalidateCharacterCache?: (() => void) | undefined;
 * }} context
 * @param {{
 *   listen?: typeof tauriListen | undefined;
 *   targetWindow?: SyncAppliedWindow | undefined;
 * }} [options]
 * @returns {Promise<() => void>}
 */
export async function installSyncAppliedBridge(context, options = {}) {
    const listenFn = options.listen ?? tauriListen;
    const targetWindow = options.targetWindow ?? /** @type {SyncAppliedWindow} */ (window);
    const dispatchSyncApplied = createSyncAppliedDispatcher({
        invalidateInvokeAll: context.invalidateInvokeAll,
        invalidateCharacterCache: context.invalidateCharacterCache,
        targetWindow,
    });

    return listenFn(
        TAURI_SYNC_APPLIED_EVENT,
        (/** @type {{ payload?: unknown } | null | undefined} */ event) => {
            dispatchSyncApplied(event?.payload);
        },
    );
}

/**
 * Registers the frontend active-state consumer for `sync:applied` events, drains any
 * events queued before consumer readiness, and coalesces burst arrivals while an
 * async refresh pass is running.
 *
 * @param {(payload: SyncAppliedPayload) => Promise<void> | void} handler
 * @param {SyncAppliedWindow} [targetWindow]
 * @param {{
 *   onError?: ((error: unknown, payload: SyncAppliedPayload) => void) | undefined;
 *   onEventReceived?: ((payload: SyncAppliedPayload) => void) | undefined;
 * }} [options]
 * @returns {() => void}
 */
export function registerSyncAppliedConsumer(
    handler,
    targetWindow = /** @type {SyncAppliedWindow} */ (window),
    options = {},
) {
    const onError = options.onError ?? ((error) => {
        console.error('TauriTavern: Failed to reconcile sync:applied event:', error);
    });
    const onEventReceived = typeof options.onEventReceived === 'function'
        ? options.onEventReceived
        : null;

    let running = false;
    let disposed = false;
    /** @type {SyncAppliedPayload | null} */
    let pending = null;

    /** @param {SyncAppliedPayload} payload */
    const notifyEventReceived = (payload) => {
        if (!onEventReceived || disposed) {
            return;
        }
        try {
            onEventReceived(payload);
        } catch (error) {
            onError(error, payload);
        }
    };

    /** @param {SyncAppliedPayload} initial */
    const runDrain = async (initial) => {
        /** @type {SyncAppliedPayload | null} */
        let current = initial;
        running = true;
        try {
            while (current && !disposed) {
                try {
                    await handler(current);
                } catch (error) {
                    onError(error, current);
                }
                if (disposed) {
                    break;
                }
                current = pending;
                pending = null;
            }
        } finally {
            running = false;
            if (disposed) {
                pending = null;
            } else if (pending) {
                const next = pending;
                pending = null;
                void runDrain(next);
            }
        }
    };

    /** @param {SyncAppliedPayload} payload */
    const enqueue = (payload) => {
        if (disposed) {
            return;
        }
        notifyEventReceived(payload);
        if (disposed) {
            return;
        }
        if (running) {
            pending = pending ? mergeSyncAppliedPayloads(pending, payload) : payload;
            return;
        }
        void runDrain(payload);
    };

    /** @param {{ detail?: unknown } | null | undefined} event */
    const onEvent = (event) => {
        const normalized = normalizeSyncAppliedPayload(event?.detail);
        if (!normalized) {
            return;
        }
        enqueue(normalized);
    };

    targetWindow.addEventListener(FRONTEND_SYNC_APPLIED_EVENT, onEvent);
    targetWindow[SYNC_APPLIED_READY_KEY] = true;

    const rawQueued = Array.isArray(targetWindow[SYNC_APPLIED_QUEUE_KEY])
        ? targetWindow[SYNC_APPLIED_QUEUE_KEY].splice(0)
        : [];
    targetWindow[SYNC_APPLIED_QUEUE_KEY] = [];

    /** @type {SyncAppliedPayload[]} */
    const validQueued = [];
    for (const item of rawQueued) {
        const normalized = normalizeSyncAppliedPayload(item);
        if (normalized) {
            validQueued.push(normalized);
        }
    }

    if (validQueued.length > 0) {
        for (const item of validQueued) {
            notifyEventReceived(item);
            if (disposed) {
                break;
            }
        }
        if (!disposed) {
            const first = validQueued[0];
            for (let index = 1; index < validQueued.length; index += 1) {
                const nextItem = validQueued[index];
                if (nextItem) {
                    pending = pending ? mergeSyncAppliedPayloads(pending, nextItem) : nextItem;
                }
            }
            if (first) {
                if (running) {
                    pending = pending ? mergeSyncAppliedPayloads(pending, first) : first;
                } else {
                    void runDrain(first);
                }
            }
        }
    }

    return () => {
        if (disposed) {
            return;
        }
        disposed = true;
        pending = null;
        targetWindow.removeEventListener(FRONTEND_SYNC_APPLIED_EVENT, onEvent);
        targetWindow[SYNC_APPLIED_READY_KEY] = false;
    };
}
