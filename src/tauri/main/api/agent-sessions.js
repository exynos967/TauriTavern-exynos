// @ts-check
import { ensureModelTargetLlmConnectionForProfile } from '../../../scripts/tauritavern/agent/model-target-llm-connection.js';
import { createActionHandle, isPlainObject } from './api-helpers.js';

/**
 * @typedef {import('../context/types.js').TauriMainContext['safeInvoke']} SafeInvoke
 */

/** @param {{ safeInvoke: SafeInvoke }} deps */
export function createAgentSessionsApi({ safeInvoke }) {
    /** @type {Set<string>} */
    const preparing = new Set();
    const invokeAny = /** @type {(command: string, args?: any) => Promise<any>} */ (safeInvoke);
    const sessionHandle = createActionHandle(invokeAny, 'agent_session_handle');

    async function load() {
        return sessionHandle('load_profile');
    }

    /** @param {TauriTavernAgentProfileDefinition} profile */
    async function save(profile) {
        if (!isPlainObject(profile)) {
            throw new Error('agent.profile_required: profile must be an object');
        }
        await ensureModelTargetLlmConnectionForProfile(profile);
        return sessionHandle('save_profile', { profile });
    }

    /** @param {{ sessionId?: string; text?: string; beforeSeq?: number }} [input] */
    async function send({ sessionId, text, beforeSeq } = {}) {
        return startRun(requireSessionId(sessionId), { kind: 'message', text, ...optionalBeforeSeq(beforeSeq) });
    }

    /** @param {{ sessionId?: string }} [input] */
    async function compact({ sessionId } = {}) {
        return startRun(requireSessionId(sessionId), { kind: 'compaction' });
    }

    /**
     * @param {string} sessionId
     * @param {{ kind: 'message'; text: string | undefined; beforeSeq?: number } | { kind: 'compaction' }} input
     */
    async function startRun(sessionId, input) {
        if (preparing.has(sessionId)) throw new Error('agent.session_busy: this Session is already preparing a run');
        preparing.add(sessionId);
        try {
            const { profile } = await load();
            if (!profile) throw new Error('agent.session_profile_missing: configure the Session Profile before sending');
            await ensureModelTargetLlmConnectionForProfile(profile);
            // Rust `ContextCompilerService` compiles Session context & compaction rebuilds in-process.
            const hostGlobal = /** @type {{ SillyTavern?: { getContext?: () => { isPromptTemplateDelegatedToThirdParty?: () => unknown } } }} */ (globalThis);
            const delegatedToThirdParty = Boolean(hostGlobal.SillyTavern?.getContext?.()?.isPromptTemplateDelegatedToThirdParty?.());
            return await sessionHandle('start_run', {
                sessionId,
                input,
                profile,
                ...(delegatedToThirdParty ? { evaluateEjs: false } : {}),
                generationIntent: { source: 'session' },
            });
        } finally {
            preparing.delete(sessionId);
        }
    }

    return {
        profile: { load, save },
        create: () => sessionHandle('create'),
        /** @param {{ sessionId?: string; beforeSeq?: number }} [input] */
        fork({ sessionId, beforeSeq } = {}) {
            return sessionHandle('fork', { sessionId: requireSessionId(sessionId), ...optionalBeforeSeq(beforeSeq) });
        },
        list: () => sessionHandle('list'),
        /** @param {{ sessionId?: string; title?: string }} input */
        rename({ sessionId, title }) {
            return sessionHandle('rename', { sessionId: requireSessionId(sessionId), title });
        },
        /** @param {{ sessionId?: string }} input */
        delete({ sessionId }) {
            return sessionHandle('delete', { sessionId: requireSessionId(sessionId) });
        },
        /** @param {{ sessionId?: string; beforeSeq?: number; limit?: number }} input */
        read(input) {
            const sessionId = requireSessionId(input?.sessionId);
            return sessionHandle('read', {
                sessionId,
                ...optionalBeforeSeq(input.beforeSeq),
                ...(input.limit == null ? {} : { limit: input.limit }),
            });
        },
        send,
        compact,
    };
}

/** @param {number | null | undefined} beforeSeq */
function optionalBeforeSeq(beforeSeq) {
    return beforeSeq == null ? {} : { beforeSeq };
}

/** @param {unknown} value */
function requireSessionId(value) {
    if (typeof value !== 'string' || !value.trim()) throw new Error('sessionId is required');
    return value.trim();
}
