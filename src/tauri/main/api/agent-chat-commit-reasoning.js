// @ts-check

/**
 * @typedef {{
 *   invocationId: string;
 *   round: number;
 *   maxChars: number;
 * }} CommitReasoningTurnRef
 *
 * @typedef {{
 *   commitInvocationIds: Set<string>;
 *   turns: CommitReasoningTurnRef[];
 *   cursor: number;
 * }} CommitReasoningState
 *
 * @typedef {{
 *   commitInvocationIds: string[];
 *   turns: CommitReasoningTurnRef[];
 *   cursor: number;
 * }} SerializedCommitReasoningState
 *
 * @typedef {{
 *   cursor: number;
 *   delta: string;
 * }} PreparedCommitReasoning
 *
 * @typedef {{
 *   source?: string;
 *   text?: string;
 *   totalChars?: number;
 *   totalWords?: number;
 *   truncated?: boolean;
 * }} ModelTurnReasoningPart
 *
 * @typedef {(input: {
 *   runId: string;
 *   invocationId: string;
 *   round: number;
 *   maxChars: number;
 * }) => Promise<TauriTavernAgentModelTurn | { reasoning?: unknown }>} ReadModelTurnFn
 */

/** @returns {CommitReasoningState} */
export function createCommitReasoningState() {
    return {
        commitInvocationIds: new Set(['inv_root']),
        turns: [],
        cursor: 0,
    };
}

/**
 * @param {CommitReasoningState} state
 * @param {TauriTavernAgentRunEvent | null | undefined} event
 */
export function trackCommitReasoningEvent(state, event) {
    const payload = asPayloadRecord(event?.payload);
    if (event?.type === 'agent_invocation_created' && payload.exitPolicy === 'run_finish_allowed') {
        state.commitInvocationIds.add(String(payload.invocationId));
    } else if (event?.type === 'model_completed'
        && payload.hasReasoning === true
        && state.commitInvocationIds.has(String(payload.invocationId || 'inv_root'))) {
        state.turns.push({
            invocationId: String(payload.invocationId || 'inv_root'),
            round: Number(payload.round),
            maxChars: Number(payload.reasoningChars),
        });
    }
}

/**
 * @param {CommitReasoningState} state
 * @param {string} runId
 * @param {ReadModelTurnFn | null | undefined} readModelTurn
 * @returns {Promise<PreparedCommitReasoning>}
 */
export async function prepareCommitReasoning(state, runId, readModelTurn) {
    const pending = state.turns.slice(state.cursor);
    if (pending.length === 0) return { cursor: state.cursor, delta: '' };
    if (typeof readModelTurn !== 'function') {
        throw new Error('agent.model_turn_reader_unavailable: readModelTurn is not available');
    }

    /** @type {string[]} */
    const text = [];
    for (const turnRef of pending) {
        const parts = reasoningParts(await readModelTurn({ runId, ...turnRef }));
        if (parts.some(part => part.truncated)) {
            throw new Error('agent.model_turn_reasoning_truncated: reasoning is incomplete');
        }
        text.push(...parts.map(part => String(part.text || '').trim()).filter(Boolean));
    }

    const delta = text.join('\n\n');
    if (!delta) {
        throw new Error('agent.model_turn_reasoning_missing: reasoning summary has no visible text');
    }
    return {
        cursor: state.turns.length,
        delta: state.cursor > 0 ? `\n\n${delta}` : delta,
    };
}

/**
 * @param {CommitReasoningState} state
 * @param {PreparedCommitReasoning} prepared
 */
export function commitPreparedReasoning(state, prepared) {
    state.cursor = prepared.cursor;
}

/**
 * @param {unknown} turn
 * @returns {ModelTurnReasoningPart[]}
 */
function reasoningParts(turn) {
    const reasoning = turn && typeof turn === 'object'
        ? /** @type {{ reasoning?: unknown }} */ (turn).reasoning
        : undefined;
    if (!Array.isArray(reasoning)) {
        throw new Error('agent.model_turn_reasoning_invalid: reasoning must be an array');
    }
    return /** @type {ModelTurnReasoningPart[]} */ (reasoning);
}

/**
 * @param {unknown} value
 * @returns {Record<string, unknown>}
 */
function asPayloadRecord(value) {
    return value && typeof value === 'object' && !Array.isArray(value)
        ? /** @type {Record<string, unknown>} */ (value)
        : {};
}
