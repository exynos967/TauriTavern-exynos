// @ts-check
import { resolveRequiredChatIdentity } from './agent-chat-identity.js';
import { createAgentRunGuidanceApi } from './agent-run-guidance.js';
import { createAgentRunRetentionApi } from './agent-run-retention.js';
import {
    createActionHandle,
    isPlainObject,
    reportAsyncError,
    requireRunId,
} from './api-helpers.js';
import { readByteResponse } from '../kernel/byte-protocol.js';
const DEFAULT_EVENT_POLL_MS = 500;
const MAX_RUN_LIST_LIMIT = 200;
const AGENT_RUN_STATUSES = new Set([
    'created',
    'initializing_workspace',
    'assembling_context',
    'calling_model',
    'compacting_context',
    'dispatching_tool',
    'applying_workspace_patch',
    'awaiting_host_commit',
    'finishing',
    'completed',
    'partial_success',
    'cancelling',
    'cancelled',
    'failed',
]);

/**
 * @typedef {import('../context/types.js').TauriMainContext['safeInvoke']} SafeInvoke
 * @typedef {{
 *   chatRef?: TauriTavernChatRef;
 *   stableChatId?: string;
 *   stable_chat_id?: string;
 *   statuses?: TauriTavernAgentRunStatus[];
 *   before?: TauriTavernAgentRunListCursor | {
 *     runId?: string;
 *     run_id?: string;
 *     createdAt?: string | Date;
 *     created_at?: string | Date;
 *   };
 *   limit?: number;
 * }} ListRunsInput
 * @typedef {{
 *   runId: string;
 *   afterSeq?: number;
 *   beforeSeq?: number;
 *   limit?: number;
 *   invocationId?: string;
 *   includeTimelineProjection?: boolean;
 * }} ReadEventsInput
 * @typedef {TauriTavernAgentWorkspacePath} WorkspaceReadInput
 * @typedef {{ runId: string; taskId: string; includeResult?: boolean }} ReadTaskDetailInput
 * @typedef {{ runId: string; invocationId?: string; round: number; maxChars?: number }} ReadModelTurnInput
 * @typedef {{
 *   chatRef?: TauriTavernChatRef;
 *   stableChatId?: string;
 *   candidateStateIds?: readonly string[];
 *   candidate_state_ids?: readonly string[];
 * }} PruneChatPersistentStatesInput
 * @typedef {{
 *   afterSeq?: number;
 *   limit?: number;
 *   intervalMs?: number;
 *   onError?: (error: unknown) => void;
 * }} SubscribeEventsOptions
 */

/**
 * @param {{ safeInvoke: SafeInvoke }} deps
 */
export function createAgentRunRuntimeApi({ safeInvoke }) {
    const invokeAny = /** @type {(command: string, args?: any) => Promise<any>} */ (safeInvoke);
    const runHandle = createActionHandle(invokeAny, 'agent_run_handle');
    const guidance = createAgentRunGuidanceApi({ safeInvoke: invokeAny });

    /** @param {string} runId */
    async function cancel(runId) {
        const normalizedRunId = requireRunId(runId);
        return runHandle('cancel_run', { runId: normalizedRunId });
    }

    /** @param {ListRunsInput} [input] */
    async function listRuns(input = {}) {
        if (!isPlainObject(input)) {
            throw new Error('Agent listRuns input must be an object');
        }

        const chatRef = input.chatRef;
        if (chatRef != null && !isPlainObject(chatRef)) {
            throw new Error('chatRef must be an object');
        }

        const stableChatId = input.stableChatId ?? input.stable_chat_id;
        if (stableChatId != null && (typeof stableChatId !== 'string' || stableChatId.length === 0)) {
            throw new Error('stableChatId must be a non-empty string');
        }
        const statuses = normalizeRunStatuses(input.statuses);
        const before = normalizeRunListBefore(input.before);
        const limit = normalizeRunListLimit(input.limit);

        return runHandle('list_runs', {
            ...(chatRef ? { chatRef } : {}),
            ...(stableChatId == null ? {} : { stableChatId }),
            ...(statuses ? { statuses } : {}),
            ...(before ? { before } : {}),
            ...(limit == null ? {} : { limit }),
        });
    }

    /** @param {ReadEventsInput} input */
    async function readEvents(input) {
        const runId = requireRunId(input?.runId);
        const hasInvocationId = Object.prototype.hasOwnProperty.call(input || {}, 'invocationId');
        const invocationId = String(input?.invocationId || '').trim();
        if (hasInvocationId && !invocationId) {
            throw new Error('invocationId cannot be empty');
        }
        return runHandle('read_events', {
            runId,
            afterSeq: input?.afterSeq,
            beforeSeq: input?.beforeSeq,
            limit: input?.limit,
            ...(invocationId ? { invocationId } : {}),
            ...(input?.includeTimelineProjection === true ? { includeTimelineProjection: true } : {}),
        });
    }

    /** @param {WorkspaceReadInput} input */
    async function readWorkspaceFile(input) {
        return runHandle('read_workspace_file', workspaceReadInput(input));
    }

    /**
     * @param {WorkspaceReadInput} input
     * @returns {Promise<Uint8Array<ArrayBuffer>>}
     */
    async function readWorkspaceBytes(input) {
        const data = await safeInvoke('read_agent_workspace_bytes', { dto: workspaceReadInput(input) });
        const bytes = readByteResponse(data);
        return bytes.buffer instanceof ArrayBuffer
            ? /** @type {Uint8Array<ArrayBuffer>} */ (bytes)
            : new Uint8Array(bytes);
    }

    /** @param {ReadTaskDetailInput} input */
    async function readTaskDetail(input) {
        const runId = requireRunId(input?.runId);
        const taskId = String(input?.taskId || '').trim();
        if (!taskId) throw new Error('taskId is required');
        const includeResult = input?.includeResult ?? false;
        if (typeof includeResult !== 'boolean') {
            throw new Error('includeResult must be a boolean');
        }
        return runHandle('read_task_detail', { runId, taskId, includeResult });
    }

    /** @param {ReadModelTurnInput} input */
    async function readModelTurn(input) {
        const runId = requireRunId(input?.runId);
        const round = Number(input?.round);
        if (!Number.isInteger(round) || round <= 0) {
            throw new Error('round must be a positive integer');
        }
        const maxChars = input?.maxChars == null ? undefined : Number(input.maxChars);
        if (maxChars != null && (!Number.isInteger(maxChars) || maxChars <= 0)) {
            throw new Error('maxChars must be a positive integer');
        }
        const invocationId = String(input?.invocationId || '').trim();

        return runHandle('read_model_turn', {
            runId,
            round,
            ...(invocationId ? { invocationId } : {}),
            ...(maxChars == null ? {} : { maxChars }),
        });
    }

    /** @param {PruneChatPersistentStatesInput} [input] */
    async function pruneChatPersistentStates(input = {}) {
        if (!isPlainObject(input)) {
            throw new Error('Agent pruneChatPersistentStates input must be an object');
        }
        const { chatRef, stableChatId } = await resolveRequiredChatIdentity(input);
        const candidateStateIdsInput = Object.prototype.hasOwnProperty.call(input, 'candidateStateIds')
            ? input.candidateStateIds
            : input.candidate_state_ids;
        const candidateStateIds = normalizeStateIdList(candidateStateIdsInput);

        return runHandle('prune_chat_persistent_states', {
            chatRef,
            stableChatId,
            candidateStateIds,
        });
    }

    /**
     * @param {string} runId
     * @param {(event: TauriTavernAgentRunEvent) => void} handler
     * @param {SubscribeEventsOptions} [options]
     * @returns {TauriTavernHostUnsubscribe}
     */
    function subscribe(runId, handler, options = {}) {
        const normalizedRunId = requireRunId(runId);
        if (typeof handler !== 'function') {
            throw new Error('handler is required');
        }

        const intervalMs = normalizePollInterval(options?.intervalMs);
        let afterSeq = Number(options?.afterSeq || 0);
        let stopped = false;
        /** @type {ReturnType<typeof setTimeout> | null} */
        let timer = null;

        const tick = async () => {
            if (stopped) {
                return;
            }

            try {
                const result = await readEvents({
                    runId: normalizedRunId,
                    afterSeq,
                    limit: options?.limit || 100,
                });
                const events = Array.isArray(result?.events) ? result.events : [];
                for (const event of events) {
                    if (stopped) return;
                    afterSeq = Math.max(afterSeq, Number(event?.seq || 0));
                    handler(event);
                }
            } catch (error) {
                if (stopped) return;
                if (typeof options?.onError === 'function') {
                    options.onError(error);
                } else {
                    reportAsyncError(error);
                }
            } finally {
                if (!stopped) {
                    timer = setTimeout(tick, intervalMs);
                }
            }
        };

        timer = setTimeout(tick, 0);

        return function unsubscribe() {
            stopped = true;
            if (timer !== null) {
                clearTimeout(timer);
                timer = null;
            }
        };
    }

    return {
        cancel,
        submitGuidance: guidance.submitGuidance,
        listRuns,
        retention: createAgentRunRetentionApi({ safeInvoke }),
        readEvents,
        readWorkspaceFile,
        readWorkspaceBytes,
        readTaskDetail,
        readModelTurn,
        pruneChatPersistentStates,
        subscribe,
    };
}

/** @param {WorkspaceReadInput} input */
function workspaceReadInput(input) {
    const rawSessionId = input && typeof input === 'object' && 'sessionId' in input ? input.sessionId : undefined;
    const rawRunId = input && typeof input === 'object' && 'runId' in input ? input.runId : undefined;
    const sessionId = String(rawSessionId || '').trim();
    const owner = sessionId ? { sessionId } : { runId: requireRunId(rawRunId) };
    const path = String(input?.path || '').trim();
    if (!path) throw new Error('path is required');
    return { ...owner, path };
}

/**
 * @template TEmpty
 * @param {unknown} value
 * @param {{
 *   arrayError: string;
 *   emptyError: string;
 *   validate?: (item: string) => void;
 *   emptyResult: TEmpty;
 * }} options
 * @returns {string[] | TEmpty}
 */
function normalizeUniqueStringList(value, { arrayError, emptyError, validate, emptyResult }) {
    if (!Array.isArray(value)) {
        throw new Error(arrayError);
    }

    /** @type {string[]} */
    const items = [];
    /** @type {Set<string>} */
    const seen = new Set();
    for (const raw of value) {
        const item = String(raw ?? '').trim();
        if (!item) {
            throw new Error(emptyError);
        }
        validate?.(item);
        if (seen.has(item)) {
            continue;
        }
        seen.add(item);
        items.push(item);
    }
    return items.length ? items : emptyResult;
}

/** @param {unknown} value */
function normalizeRunStatuses(value) {
    if (value == null) {
        return undefined;
    }
    return normalizeUniqueStringList(value, {
        arrayError: 'statuses must be an array',
        emptyError: 'statuses contains an empty status',
        validate: (status) => {
            if (!AGENT_RUN_STATUSES.has(status)) {
                throw new Error(`unknown agent run status: ${status}`);
            }
        },
        emptyResult: undefined,
    });
}

/** @param {unknown} value */
function normalizeRunListBefore(value) {
    if (value == null) {
        return undefined;
    }
    if (!isPlainObject(value)) {
        throw new Error('before must be an object');
    }

    const runId = String(value.runId ?? value.run_id ?? '').trim();
    if (!runId) {
        throw new Error('before.runId is required');
    }
    const createdAt = normalizeRunListCursorTimestamp(value.createdAt ?? value.created_at);
    return { createdAt, runId };
}

/** @param {unknown} value */
function normalizeRunListCursorTimestamp(value) {
    if (value instanceof Date) {
        if (Number.isNaN(value.getTime())) {
            throw new Error('before.createdAt must be a valid timestamp');
        }
        return value.toISOString();
    }
    const timestamp = String(value ?? '').trim();
    if (!timestamp) {
        throw new Error('before.createdAt is required');
    }
    const parsed = new Date(timestamp);
    if (Number.isNaN(parsed.getTime())) {
        throw new Error('before.createdAt must be a valid timestamp');
    }
    return parsed.toISOString();
}

/** @param {unknown} value */
function normalizeRunListLimit(value) {
    if (value == null) {
        return undefined;
    }
    const limit = Number(value);
    if (!Number.isInteger(limit) || limit <= 0 || limit > MAX_RUN_LIST_LIMIT) {
        throw new Error(`limit must be an integer between 1 and ${MAX_RUN_LIST_LIMIT}`);
    }
    return limit;
}

/** @param {unknown} value */
function normalizeStateIdList(value) {
    return normalizeUniqueStringList(value, {
        arrayError: 'candidateStateIds must be an array',
        emptyError: 'candidateStateIds contains an empty state id',
        emptyResult: /** @type {string[]} */ ([]),
    });
}

/** @param {unknown} value */
function normalizePollInterval(value) {
    const intervalMs = Number(value || DEFAULT_EVENT_POLL_MS);
    if (!Number.isFinite(intervalMs) || intervalMs < 100) {
        return DEFAULT_EVENT_POLL_MS;
    }
    return intervalMs;
}
