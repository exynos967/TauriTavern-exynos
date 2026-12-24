// @ts-check

import { registerSyncAppliedConsumer } from '../../tauri/main/bootstrap/sync-applied-bridge.js';
import { SYNC_APPLIED_KNOWN_SCOPES } from '../../tauri/main/kernel/invokes/invoke-policies.js';

const DEFAULT_AGENT_RUN_STATE_CHANGED_EVENT = 'tauritavern-agent-run-state-changed';

/** @type {ReadonlySet<string>} */
const SETTINGS_RELOAD_SCOPES = new Set([
    'settings',
    'presets',
    'world_info',
    'extensions',
    'mcp',
]);

/**
 * @typedef {import('../../tauri/main/bootstrap/sync-applied-bridge.js').SyncAppliedPayload} SyncAppliedPayload
 * @typedef {import('../../tauri/main/bootstrap/sync-applied-bridge.js').SyncAppliedWindow} SyncAppliedWindow
 * @typedef {{
 *   reloadSettings: boolean;
 *   reloadCharacters: boolean;
 *   reloadChats: boolean;
 * }} SyncAppliedReloadPlan
 * @typedef {{
 *   on: (event: string, listener: (...args: any[]) => void) => void;
 *   removeListener?: ((event: string, listener: (...args: any[]) => void) => void) | undefined;
 *   off?: ((event: string, listener: (...args: any[]) => void) => void) | undefined;
 * }} SyncAppliedEventSource
 * @typedef {{
 *   GENERATION_ENDED: string;
 *   GENERATION_STOPPED: string;
 *   GROUP_WRAPPER_FINISHED?: string | undefined;
 * }} SyncAppliedEventTypes
 * @typedef {{
 *   cancelPendingSettingsSave: () => void;
 *   cancelPendingGlobalVariablesSaves?: (() => void) | undefined;
 *   cancelPendingWorldInfoSettingsSave?: (() => void) | undefined;
 *   cancelDebouncedChatSave: () => void;
 *   cancelDebouncedMetadataSave?: (() => void) | undefined;
 *   markActiveChatRevisionSupersededBySync?: (() => void) | undefined;
 *   isPageReloadPending?: (() => boolean) | undefined;
 *   getSettings: () => Promise<unknown>;
 *   getCharacters: () => Promise<unknown>;
 *   reloadCurrentChat: () => Promise<unknown>;
 *   isGenerationActive: () => boolean;
 *   isGroupGenerating?: (() => boolean) | undefined;
 *   eventSource: SyncAppliedEventSource;
 *   eventTypes: SyncAppliedEventTypes;
 *   agentRunStateChangedEvent?: string | undefined;
 *   targetWindow?: SyncAppliedWindow | undefined;
 *   onError?: ((error: unknown, stage: string) => void) | undefined;
 * }} SyncAppliedReconcilerDeps
 */

/**
 * Maps a normalized `sync:applied` payload to active-state reload actions.
 * Unknown or empty scopes fail safe to a full reload across settings, characters, and chats.
 *
 * @param {Pick<SyncAppliedPayload, 'allDatasets' | 'scopes'> | null | undefined} payload
 * @returns {SyncAppliedReloadPlan}
 */
export function classifySyncAppliedScopes(payload) {
    if (!payload || payload.allDatasets || !Array.isArray(payload.scopes) || payload.scopes.length === 0) {
        return {
            reloadSettings: true,
            reloadCharacters: true,
            reloadChats: true,
        };
    }

    let reloadSettings = false;
    let reloadCharacters = false;
    let reloadChats = false;

    for (const scope of payload.scopes) {
        if (!SYNC_APPLIED_KNOWN_SCOPES.has(scope)) {
            return {
                reloadSettings: true,
                reloadCharacters: true,
                reloadChats: true,
            };
        }
        if (SETTINGS_RELOAD_SCOPES.has(scope)) {
            reloadSettings = true;
        }
        if (scope === 'characters') {
            reloadCharacters = true;
        }
        if (scope === 'chats') {
            reloadChats = true;
        }
    }

    return {
        reloadSettings,
        reloadCharacters,
        reloadChats,
    };
}

/**
 * Installs the frontend post-sync active-state reconciler.
 *
 * Guarantees:
 * - Cancels pending debounced settings, global-variable, world-info, chat, and metadata saves
 *   synchronously on `sync:applied` arrival (even while an earlier reconcile pass is running)
 *   and defensively before reload IPC so stale timers cannot overwrite freshly synced state.
 * - Defers `reloadCurrentChat()` while generation or an Agent Run is active and replays it
 *   only once generation is truly inactive, serialized on one shared chain with live sync passes.
 * - Isolates reload errors so the coalescing consumer queue is never wedged.
 *
 * @param {SyncAppliedReconcilerDeps} deps
 * @returns {{
 *   dispose: () => void;
 *   isPendingChatReload: () => boolean;
 *   notifyGenerationStateChanged: () => void;
 * }}
 */
export function installSyncAppliedReconciler(deps) {
    const {
        cancelPendingSettingsSave,
        cancelPendingGlobalVariablesSaves,
        cancelPendingWorldInfoSettingsSave,
        cancelDebouncedChatSave,
        cancelDebouncedMetadataSave,
        markActiveChatRevisionSupersededBySync,
        isPageReloadPending = () => false,
        getSettings,
        getCharacters,
        reloadCurrentChat,
        isGenerationActive,
        isGroupGenerating,
        eventSource,
        eventTypes,
        agentRunStateChangedEvent = DEFAULT_AGENT_RUN_STATE_CHANGED_EVENT,
        targetWindow,
        onError = (error, stage) => {
            console.error(`TauriTavern: Failed post-sync reconciliation (${stage}):`, error);
        },
    } = deps;

    const resolvedWindow = targetWindow
        ?? (typeof window !== 'undefined' ? /** @type {SyncAppliedWindow} */ (window) : undefined);

    let disposed = false;
    let pendingPostSyncChatReload = false;
    let deferredCheckScheduled = false;
    let deferredRunQueued = false;
    /** @type {Promise<void> | null} */
    let activeOperation = null;
    /** @type {Set<SyncAppliedPayload>} */
    const synchronouslyCancelledPayloads = new Set();

    const isBusyGenerating = () => Boolean(isGenerationActive() || isGroupGenerating?.());

    const cancelChatDebouncers = () => {
        cancelDebouncedChatSave();
        cancelDebouncedMetadataSave?.();
    };

    const cancelSettingsDebouncers = () => {
        cancelPendingSettingsSave();
        cancelPendingGlobalVariablesSaves?.();
        cancelPendingWorldInfoSettingsSave?.();
    };

    /** @param {SyncAppliedReloadPlan} plan */
    const invalidateAffectedSaves = (plan) => {
        if (plan.reloadSettings) {
            cancelSettingsDebouncers();
        }
        if (plan.reloadChats) {
            cancelChatDebouncers();
            if (!isBusyGenerating()) {
                markActiveChatRevisionSupersededBySync?.();
            }
        }
    };

    /**
     * Shares ONE serialized async execution chain across both live `sync:applied` passes
     * and deferred post-generation chat reloads so they can never overlap in either direction.
     *
     * @param {(waited: boolean) => Promise<void>} task
     * @returns {Promise<void>}
     */
    const runSerialized = (task) => {
        const previous = activeOperation;
        /** @type {Promise<void> | null} */
        let current = null;

        const execute = async (/** @type {boolean} */ waited) => {
            try {
                await task(waited);
            } finally {
                if (activeOperation === current) {
                    activeOperation = null;
                }
            }
        };

        current = previous
            ? previous.then(() => execute(true), () => execute(true))
            : execute(false);

        activeOperation = current;
        return current;
    };

    /** @param {string} stage */
    const reloadSyncedChat = async (stage, invalidatedThisTick = false) => {
        pendingPostSyncChatReload = false;
        try {
            if (!invalidatedThisTick) {
                cancelChatDebouncers();
                markActiveChatRevisionSupersededBySync?.();
            }
            if (!isPageReloadPending()) {
                await reloadCurrentChat();
            }
        } catch (error) {
            onError(error, stage);
        }
    };

    const runDeferredChatReloadIfReady = async () => {
        deferredRunQueued = false;
        if (!disposed && pendingPostSyncChatReload && !isBusyGenerating()) {
            await reloadSyncedChat('deferred_chat_reload');
        }
    };

    const flushDeferredChatReload = () => {
        deferredCheckScheduled = false;
        if (disposed || !pendingPostSyncChatReload || deferredRunQueued) {
            return;
        }
        if (!activeOperation && isBusyGenerating()) {
            return;
        }

        deferredRunQueued = true;
        void runSerialized(runDeferredChatReloadIfReady);
    };

    const scheduleDeferredChatReloadCheck = () => {
        if (disposed || !pendingPostSyncChatReload) {
            return;
        }
        if (deferredCheckScheduled) {
            return;
        }
        deferredCheckScheduled = true;
        queueMicrotask(flushDeferredChatReload);
    };

    const onGenerationEnded = () => scheduleDeferredChatReloadCheck();
    const onGenerationStopped = () => scheduleDeferredChatReloadCheck();
    const onGroupWrapperFinished = () => scheduleDeferredChatReloadCheck();
    const onAgentRunStateChanged = () => scheduleDeferredChatReloadCheck();

    eventSource.on(eventTypes.GENERATION_ENDED, onGenerationEnded);
    eventSource.on(eventTypes.GENERATION_STOPPED, onGenerationStopped);
    if (eventTypes.GROUP_WRAPPER_FINISHED) {
        eventSource.on(eventTypes.GROUP_WRAPPER_FINISHED, onGroupWrapperFinished);
    }
    if (resolvedWindow && typeof resolvedWindow.addEventListener === 'function') {
        resolvedWindow.addEventListener(agentRunStateChangedEvent, onAgentRunStateChanged);
    }

    /** @param {SyncAppliedPayload} payload */
    const handleSyncApplied = (payload) => runSerialized(async (waited) => {
        if (disposed) {
            return;
        }

        const plan = classifySyncAppliedScopes(payload);
        const cancelledOnArrivalTick = !waited && synchronouslyCancelledPayloads.delete(payload);

        // Keep defensive cancellation right before actual reload passes whenever an async
        // boundary elapsed after `onEventReceived` cancelled on arrival.
        if (!cancelledOnArrivalTick) {
            invalidateAffectedSaves(plan);
        }
        // A full reload owns the new snapshot. Refreshing revisions here would
        // authorize writes from extensions still holding the previous settings.
        if (isPageReloadPending()) {
            return;
        }

        let didAsyncStage = false;

        if (plan.reloadSettings && !disposed) {
            didAsyncStage = true;
            try {
                await getSettings();
            } catch (error) {
                onError(error, 'settings');
            }
        }

        if (plan.reloadCharacters && !disposed && !isPageReloadPending()) {
            didAsyncStage = true;
            try {
                await getCharacters();
            } catch (error) {
                onError(error, 'characters');
            }
        }

        if ((plan.reloadChats || pendingPostSyncChatReload) && !disposed) {
            if (isBusyGenerating()) {
                pendingPostSyncChatReload = true;
                return;
            }

            await reloadSyncedChat('chats', plan.reloadChats && !didAsyncStage);
        }
    });

    const unsubscribeConsumer = registerSyncAppliedConsumer(
        handleSyncApplied,
        resolvedWindow,
        {
            onError: (error) => onError(error, 'consumer'),
            onEventReceived(payload) {
                if (disposed) {
                    return;
                }
                invalidateAffectedSaves(classifySyncAppliedScopes(payload));
                synchronouslyCancelledPayloads.add(payload);
                queueMicrotask(() => {
                    synchronouslyCancelledPayloads.delete(payload);
                });
            },
        },
    );

    const removeEventListener = (/** @type {string} */ eventName, /** @type {(...args: any[]) => void} */ listener) => {
        if (typeof eventSource.removeListener === 'function') {
            eventSource.removeListener(eventName, listener);
        } else if (typeof eventSource.off === 'function') {
            eventSource.off(eventName, listener);
        }
    };

    return {
        dispose() {
            if (disposed) {
                return;
            }
            disposed = true;
            pendingPostSyncChatReload = false;
            deferredCheckScheduled = false;
            deferredRunQueued = false;
            synchronouslyCancelledPayloads.clear();
            unsubscribeConsumer();
            removeEventListener(eventTypes.GENERATION_ENDED, onGenerationEnded);
            removeEventListener(eventTypes.GENERATION_STOPPED, onGenerationStopped);
            if (eventTypes.GROUP_WRAPPER_FINISHED) {
                removeEventListener(eventTypes.GROUP_WRAPPER_FINISHED, onGroupWrapperFinished);
            }
            if (resolvedWindow && typeof resolvedWindow.removeEventListener === 'function') {
                resolvedWindow.removeEventListener(agentRunStateChangedEvent, onAgentRunStateChanged);
            }
        },
        isPendingChatReload() {
            return pendingPostSyncChatReload;
        },
        notifyGenerationStateChanged() {
            scheduleDeferredChatReloadCheck();
        },
    };
}
