import type { NativeShellState } from '../types.ts';

const stripPng = (avatar: string): string => avatar.replace(/\.png$/iu, '');
const isPlainObject = (v: unknown): v is Record<string, unknown> =>
    typeof v === 'object' && v !== null && !Array.isArray(v);

export type CanonicalSandboxMirrorOptions = {
    contextEpoch?: number;
    revision?: number;
    messageId?: number;
    swipeId?: number;
};

type ParsedMessageScopeKey = { msgPart: string; swipePart: string | undefined };

function parseMessageScopeKey(scopeKey: string, stableChatId: string | null): ParsedMessageScopeKey | null {
    if (scopeKey.slice(0, 8) !== 'message:') return null;
    const body = scopeKey.slice(8);
    if (stableChatId) {
        const expectedPrefix = `${stableChatId}:`;
        if (body.slice(0, expectedPrefix.length) !== expectedPrefix) return null;
        const segs = body.slice(expectedPrefix.length).split(':');
        if (segs.length < 1 || segs.length > 2 || !segs[0]) return null;
        return { msgPart: segs[0], swipePart: segs.length === 2 && segs[1] !== '' ? segs[1] : undefined };
    }
    const segs = body.split(':');
    if (segs.length < 2 || segs.length > 3 || !segs[1]) return null;
    return { msgPart: segs[1], swipePart: segs.length === 3 && segs[2] !== '' ? segs[2] : undefined };
}

function resolveExactMessageVars(
    messageBucketsByKey: ReadonlyMap<string, Record<string, unknown>>,
    stableChatId: string | null,
    messageId: number | undefined,
    swipeId: number | undefined,
): Record<string, unknown> {
    if (!stableChatId || messageId === undefined) return {};
    const baseKey = `message:${stableChatId}:${messageId}`;
    if (swipeId !== undefined) {
        const exactSwipe = messageBucketsByKey.get(`${baseKey}:${swipeId}`);
        if (exactSwipe) return exactSwipe;
    }
    return messageBucketsByKey.get(`${baseKey}:`) ?? messageBucketsByKey.get(baseKey) ?? {};
}

/**
 * Builds the canonical mirror payload consumed by `prelude-snapshot.js` and `prelude-mirror.js`
 * inside both floor sandbox iframes (`TavernHelperSandboxFrame`) and `ScopedScriptRuntime`
 * background scripts. Populates `variables.*` and `worldbooks.*` so initial synchronous reads
 * (`getVariables`, `getCharWorldbooks`, `SillyTavern.getContext()`) reflect live store state.
 */
export function buildCanonicalSandboxMirror(
    state: NativeShellState,
    opts: CanonicalSandboxMirrorOptions = {},
): Record<string, unknown> {
    const avatar = state.selectedCharacterAvatar;
    const stem = avatar ? stripPng(avatar) : '';
    const charObj = avatar ? state.characters.find((c) => c.avatar === avatar) : undefined;
    const charName = charObj?.name ?? '';
    const lastMsg = state.messages[state.messages.length - 1];

    const byScopeKey: Record<string, Record<string, unknown>> = {};
    const scriptVars: Record<string, Record<string, unknown>> = {};
    const extensionVars: Record<string, Record<string, unknown>> = {};
    const messageById: Record<string, Record<string, unknown>> = {};
    const messageBucketsByKey = new Map<string, Record<string, unknown>>();

    let presetVars: Record<string, unknown> = {};
    let characterVars: Record<string, unknown> = {};

    const presetKey = state.selectedPresetName ? `preset:${state.selectedPresetName}` : '';
    const charKey = stem ? `character:${stem}` : '';
    const targetMsg = opts.messageId !== undefined ? state.messages.find((m) => m.messageId === opts.messageId) : lastMsg;
    const targetMsgId = opts.messageId ?? lastMsg?.messageId;
    const targetSwipeId = opts.swipeId ?? targetMsg?.swipeId;

    for (const bucket of Object.values(state.scopedVariables)) {
        if (!bucket.loaded || !isPlainObject(bucket.variables)) continue;
        byScopeKey[bucket.scopeKey] = bucket.variables;
        if (bucket.scope === 'preset' && (!presetKey || bucket.scopeKey === presetKey)) {
            presetVars = bucket.variables;
        } else if (bucket.scope === 'character' && (!charKey || bucket.scopeKey === charKey)) {
            characterVars = bucket.variables;
        } else if (bucket.scope === 'script') {
            scriptVars[bucket.scopeKey] = bucket.variables;
        } else if (bucket.scope === 'extension') {
            extensionVars[bucket.scopeKey] = bucket.variables;
        } else if (bucket.scope === 'message') {
            const parsed = parseMessageScopeKey(bucket.scopeKey, state.stableChatId);
            if (parsed) {
                messageBucketsByKey.set(bucket.scopeKey, bucket.variables);
                const slot = parsed.swipePart !== undefined ? `${parsed.msgPart}:${parsed.swipePart}` : parsed.msgPart;
                messageById[slot] = bucket.variables;
            }
        }
    }

    const messageVars = resolveExactMessageVars(messageBucketsByKey, state.stableChatId, targetMsgId, targetSwipeId);
    const latestMessageVars = resolveExactMessageVars(messageBucketsByKey, state.stableChatId, lastMsg?.messageId, lastMsg?.swipeId);

    const worldbookNames = state.worldBooks.map((b) => b.name);
    const charWorldbooks = {
        primary: charObj?.worldBook ?? null,
        additional: [] as string[],
    };
    const chatRows = state.messages.map((m) => ({
        message_id: m.messageId,
        name: m.name,
        is_user: m.role === 'user',
        is_system: m.role === 'system',
        mes: m.content,
        swipes: m.swipes,
        swipe_id: m.swipeId,
    }));

    return {
        ...(stem && state.selectedChatFile
            ? { chatRef: { kind: 'character' as const, characterId: stem, fileName: state.selectedChatFile } }
            : {}),
        ...(state.stableChatId ? { stableChatId: state.stableChatId, chatId: state.stableChatId } : {}),
        ...(stem ? { characterId: stem } : {}),
        ...(charName ? { characterName: charName, name2: charName } : {}),
        ...(state.selectedPresetName ? { presetName: state.selectedPresetName } : {}),
        ...(state.activeStateId ? { stateId: state.activeStateId } : {}),
        name1: '调查员',
        lastMessageId: lastMsg ? lastMsg.messageId : -1,
        contextEpoch: opts.contextEpoch ?? 0,
        revision: opts.revision ?? 1,
        chat: chatRows,
        variables: {
            global: state.globalVariables,
            preset: presetVars,
            character: characterVars,
            chat: state.chatVariables,
            message: messageVars,
            latestMessage: latestMessageVars,
            messageById,
            script: scriptVars,
            extension: extensionVars,
            byScopeKey,
        },
        worldbooks: {
            names: worldbookNames,
            globalNames: worldbookNames,
            charBooks: charWorldbooks,
            chatBookName: state.selectedWorldBook ?? null,
        },
    };
}
