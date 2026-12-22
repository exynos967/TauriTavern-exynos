import { ensureModelTargetLlmConnectionForProfile } from '../../../scripts/tauritavern/agent/model-target-llm-connection.js';
import { createActionHandle, isPlainObject } from './api-helpers.js';

export function createAgentSessionsApi({ safeInvoke }) {
    const preparing = new Set();
    const sessionHandle = createActionHandle(safeInvoke, 'agent_session_handle');

    async function load() {
        return sessionHandle('load_profile');
    }

    async function save(profile) {
        if (!isPlainObject(profile)) {
            throw new Error('agent.profile_required: profile must be an object');
        }
        await ensureModelTargetLlmConnectionForProfile(profile);
        return sessionHandle('save_profile', { profile });
    }

    async function send({ sessionId, text } = {}) {
        return startRun(requireSessionId(sessionId), { kind: 'message', text });
    }

    async function compact({ sessionId } = {}) {
        return startRun(requireSessionId(sessionId), { kind: 'compaction' });
    }

    async function startRun(sessionId, input) {
        if (preparing.has(sessionId)) throw new Error('agent.session_busy: this Session is already preparing a run');
        preparing.add(sessionId);
        try {
            const { profile } = await load();
            if (!profile) throw new Error('agent.session_profile_missing: configure the Session Profile before sending');
            await ensureModelTargetLlmConnectionForProfile(profile);
            // Rust `ContextCompilerService` compiles Session context & compaction rebuilds in-process.
            const delegatedToThirdParty = Boolean(globalThis.SillyTavern?.getContext?.()?.isPromptTemplateDelegatedToThirdParty?.());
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
        list: () => sessionHandle('list'),
        rename({ sessionId, title }) {
            return sessionHandle('rename', { sessionId: requireSessionId(sessionId), title });
        },
        delete({ sessionId }) {
            return sessionHandle('delete', { sessionId: requireSessionId(sessionId) });
        },
        read(input) {
            const sessionId = requireSessionId(input?.sessionId);
            return sessionHandle('read', {
                sessionId,
                ...(input.beforeSeq == null ? {} : { beforeSeq: input.beforeSeq }),
                ...(input.limit == null ? {} : { limit: input.limit }),
            });
        },
        send,
        compact,
    };
}

function requireSessionId(value) {
    if (typeof value !== 'string' || !value.trim()) throw new Error('sessionId is required');
    return value.trim();
}
