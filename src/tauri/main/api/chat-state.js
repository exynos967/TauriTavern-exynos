// @ts-check

import { getActiveChatSnapshot } from '../adapters/st/active-chat-ref.js';

/** @param {string} text */
async function sha256Hex(text) {
    if (globalThis.crypto?.subtle) {
        const digest = await globalThis.crypto.subtle.digest('SHA-256', new TextEncoder().encode(text));
        return Array.from(new Uint8Array(digest), byte => byte.toString(16).padStart(2, '0')).join('');
    }
    const { sha256 } = await import('../../../lib.js');
    return String(await sha256(text));
}

/** @param {Pick<import('../context/types.js').TauriMainContext, 'safeInvoke'>} context */
export function createChatStateApi(context) {
    /**
     * @param {string} action
     * @param {Record<string, unknown>} [fields]
     */
    const request = (action, fields = {}) => context.safeInvoke('chat_state_handle', { request: { action, ...fields } });
    /**
     * @param {TauriTavernChatRef} chatRef
     * @param {string} stableChatId
     */
    const resolveWorkspaceKey = async (chatRef, stableChatId) => {
        const digest = await sha256Hex(JSON.stringify({ kind: chatRef.kind, stableChatId }));
        return `chat_${digest.slice(0, 16).toLowerCase()}`;
    };
    return {
        /** @param {string} workspaceKey */
        listStates: (workspaceKey) => request('list_states', { workspaceKey }),
        /** @param {string} workspaceKey @param {string} stateId */
        getState: (workspaceKey, stateId) => request('get_state', { workspaceKey, stateId }),
        /** @param {Record<string, unknown>} options */
        commitState: (options) => request('commit_state', options),
        /** @param {{ workspaceKey: string; retainedStateIds: string[] }} options */
        pruneUnreachableStates: (options) => request('prune_unreachable_states', options),
        /** @param {{ chatRef: TauriTavernChatRef; stableChatId: string }} options */
        prunePersistedChatStates: (options) => request('prune_persisted_chat_states', options),
        getGlobalVariables: () => request('get_global_variables'),
        /** @param {Record<string, unknown>} variables */
        setGlobalVariables: (variables) => request('set_global_variables', { variables }),
        resolveWorkspaceKey,
        async resolveCurrentWorkspaceKey() {
            const { ref } = getActiveChatSnapshot();
            const stableChatId = ref.kind === 'group'
                ? ref.chatId
                : await context.safeInvoke('chat_api_handle', { request: {
                    action: 'get_character_integrity', characterName: ref.characterId, fileName: ref.fileName,
                } });
            if (stableChatId === null || stableChatId === undefined) throw new Error('Chat has no stable identity');
            return resolveWorkspaceKey(ref, String(stableChatId));
        },
    };
}
