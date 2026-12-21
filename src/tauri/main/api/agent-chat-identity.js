// @ts-check

/** @param {any} chatRef */
export async function resolveStableChatId(chatRef) {
    const chatApi = window.__TAURITAVERN__?.api?.chat;
    if (!chatApi || typeof chatApi.open !== 'function') {
        throw new Error('api.chat is required to resolve stableChatId');
    }

    const handle = chatApi.open(chatRef);
    if (!handle || typeof handle.stableId !== 'function') {
        throw new Error('api.chat.open(ref).stableId is required to resolve stableChatId');
    }

    return handle.stableId();
}

/** @param {{chatRef?: any, stableChatId?: string}} [input] */
export async function resolveRequiredChatIdentity(input = {}) {
    const chatRef = input.chatRef || window.__TAURITAVERN__?.api?.chat?.current?.ref?.();
    if (!chatRef || typeof chatRef !== 'object') {
        throw new Error('chatRef is required');
    }

    const stableChatId = input.stableChatId ?? await resolveStableChatId(chatRef);
    if (typeof stableChatId !== 'string' || stableChatId.length === 0) {
        throw new Error('stableChatId must be a non-empty string');
    }

    return { chatRef, stableChatId };
}

/** @param {any} expectedRef @param {string|null} [expectedStableChatId] */
export async function assertCurrentChat(expectedRef, expectedStableChatId = null) {
    const currentRef = window.__TAURITAVERN__?.api?.chat?.current?.ref?.();
    if (sameChatRef(currentRef, expectedRef)) return;

    if (expectedStableChatId != null && await resolveStableChatId(currentRef) === expectedStableChatId) return;

    throw new Error('agent.commit_chat_mismatch: active chat changed before commit');
}

/** @param {any|null|undefined} a @param {any|null|undefined} b */
function sameChatRef(a, b) {
    if (!a || !b || a.kind !== b.kind) return false;
    if (a.kind === 'character') {
        return String(a.characterId || '') === String(b.characterId || '')
            && String(a.fileName || '') === String(b.fileName || '');
    }
    return String(a.chatId || '') === String(b.chatId || '');
}
