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

/** @param {import('../context/types.js').TauriMainContext} context */
export function createChatStateApi(context) {
    const request = (action, fields = {}) => context.safeInvoke('chat_state_handle', { request: { action, ...fields } });
    const resolveWorkspaceKey = async (chatRef, stableChatId) => {
        const digest = await sha256Hex(JSON.stringify({ kind: chatRef.kind, stableChatId }));
        return `chat_${digest.slice(0, 16).toLowerCase()}`;
    };
    return {
        listStates: (workspaceKey) => request('list_states', { workspaceKey }),
        getState: (workspaceKey, stateId) => request('get_state', { workspaceKey, stateId }),
        commitState: (options) => request('commit_state', options),
        pruneUnreachableStates: (options) => request('prune_unreachable_states', options),
        prunePersistedChatStates: (options) => request('prune_persisted_chat_states', options),
        getGlobalVariables: () => request('get_global_variables'),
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
