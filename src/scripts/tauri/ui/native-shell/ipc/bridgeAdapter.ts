import type { NativeShellClient, NativeShellState, NativeVariableSnapshot, NativeVariableTargetOption } from '../types.ts';
import { asBool, asStr, asStrArr, isRecord } from './mappers.ts';

export type NativeBridgeAdapterOptions = {
    getState?: () => NativeShellState;
    onMutated?: (kind: 'chat' | 'variables' | 'worldinfo') => void;
    runSerializedChatMutation?: <T>(action: string, fn: () => Promise<T>, options?: { structural?: boolean }) => Promise<T>;
};

function toTargetOption(option?: TauriTavernHelperVariableOption): NativeVariableTargetOption {
    const scope: TauriTavernHelperVariableScope = option?.scope ?? option?.type ?? 'chat';
    const rawMsg = option?.messageId ?? option?.message_id;
    const rawSwipe = option?.swipeId ?? option?.swipe_id;
    const scriptId = option?.scriptId ?? option?.script_id;
    const extensionId = option?.extensionId ?? option?.extension_id;
    return {
        scope,
        ...(typeof rawMsg === 'number' && Number.isFinite(rawMsg) ? { messageId: rawMsg } : {}),
        ...(typeof rawSwipe === 'number' && Number.isFinite(rawSwipe) ? { swipeId: rawSwipe } : {}),
        ...(typeof scriptId === 'string' && scriptId.trim() ? {
            scriptTarget: {
                scope: option?.scriptScopeKind ?? option?.script_scope_kind ?? 'global',
                ownerId: option?.scriptOwnerId ?? option?.script_owner_id ?? '',
                id: scriptId.trim(),
            },
        } : {}),
        ...(typeof extensionId === 'string' && extensionId.trim() ? { extensionId: extensionId.trim() } : {}),
    };
}

export function createBridgeAdapter(
    client: NativeShellClient,
    optionsOrGetState?: NativeBridgeAdapterOptions | (() => NativeShellState),
): TauriTavernHelperApi {
    const getState = typeof optionsOrGetState === 'function' ? optionsOrGetState : optionsOrGetState?.getState;
    const onMutated = typeof optionsOrGetState === 'function' ? undefined : optionsOrGetState?.onMutated;
    const runSerializedChatMutation = typeof optionsOrGetState === 'function' ? undefined : optionsOrGetState?.runSerializedChatMutation;
    const withChatMutation = <T>(action: string, fn: () => Promise<T>, options?: { structural?: boolean }): Promise<T> =>
        (runSerializedChatMutation ? runSerializedChatMutation(action, fn, options) : fn());
    const subscribers = new Map<string, Set<(event: { type: TauriTavernHelperEventType; args: unknown[] }) => void>>();
    const mirrorListeners = new Set<(payload: Record<string, unknown>) => void>();

    const emitEvent = (type: TauriTavernHelperEventType, ...args: unknown[]) => {
        for (const key of [type, '*']) for (const fn of Array.from(subscribers.get(key) ?? [])) fn({ type, args });
    };
    const emitMirrorSync = (payload: Record<string, unknown>) => {
        for (const fn of Array.from(mirrorListeners)) fn(payload);
    };
    const publishVar = (snap: NativeVariableSnapshot): NativeVariableSnapshot => {
        emitMirrorSync({
            scope: snap.scope, scopeKey: snap.scopeKey, revision: snap.revision, variables: snap.variables, stateId: snap.stateId,
            ...(snap.resolvedMessageId !== undefined ? { resolvedMessageId: snap.resolvedMessageId } : {}),
            ...(snap.resolvedSwipeId !== undefined ? { resolvedSwipeId: snap.resolvedSwipeId } : {}),
        });
        emitEvent('VARIABLES_UPDATED', snap.variables, snap.scope, snap.scopeKey, snap.revision);
        onMutated?.('variables');
        return snap;
    };

    return Object.freeze({
        getVariables: (ctx, option) => client.getVariables(ctx, toTargetOption(option)),
        replaceVariables: async (ctx, variables, option) => publishVar(await client.replaceVariables(ctx, variables, toTargetOption(option))),
        insertOrAssignVariables: async (ctx, variables, option) => publishVar(await client.insertOrAssignVariables(ctx, variables, toTargetOption(option))),
        deleteVariable: async (ctx, path, option) => publishVar(await client.deleteVariableAtomic(ctx, path, toTargetOption(option))),
        getLorebookNames: async () => (await client.listWorldBooks()).map((b) => b.name),
        getCharLorebooks: () => {
            const st = getState?.();
            const ch = st?.characters.find((c) => c.avatar === st.selectedCharacterAvatar);
            return Promise.resolve({ primary: ch?.worldBook ?? null, additional: [] });
        },
        getCurrentCharPrimaryLorebook: () => {
            const st = getState?.();
            const ch = st?.characters.find((c) => c.avatar === st.selectedCharacterAvatar);
            return Promise.resolve(ch?.worldBook ?? null);
        },
        getLorebookEntries: async (book) => (await client.listWorldEntries(book)).map((e) => ({ ...e })),
        setLorebookEntries: async (book, entries) => {
            const saved = await client.setLorebookEntriesRaw(book, entries);
            emitEvent('WORLDINFO_UPDATED', book); onMutated?.('worldinfo');
            return saved;
        },
        createLorebookEntries: async (book, entries) => {
            const created = await client.createLorebookEntriesRaw(book, entries);
            emitEvent('WORLDINFO_UPDATED', book); onMutated?.('worldinfo');
            return created;
        },
        deleteLorebookEntries: async (book, uids) => {
            const res = await client.deleteLorebookEntriesRaw(book, uids);
            emitEvent('WORLDINFO_UPDATED', book); onMutated?.('worldinfo');
            return res;
        },
        getChatMessages: (ctx, range, opts) => client.getChatMessagesRaw(ctx, range !== undefined ? String(range) : '0--1', opts),
        setChatMessages: async (ctx, patches) => {
            const updated = await withChatMutation('bridge.setChatMessages', () => client.setChatMessagesRaw(ctx, patches), { structural: false });
            emitEvent('MESSAGE_UPDATED', updated); onMutated?.('chat');
            return updated;
        },
        createChatMessages: async (ctx, messages) => {
            const created = await withChatMutation('bridge.createChatMessages', () => client.createChatMessagesRaw(ctx, messages), { structural: true });
            emitEvent('MESSAGE_RECEIVED', created);
            if (!runSerializedChatMutation) onMutated?.('chat');
            return created;
        },
        deleteChatMessages: async (ctx, ids) => {
            const res = await withChatMutation('bridge.deleteChatMessages', () => client.deleteChatMessages(ctx, ids), { structural: true });
            emitEvent('MESSAGE_DELETED', ids);
            if (!runSerializedChatMutation) onMutated?.('chat');
            return res;
        },
        getLastMessageId: (ctx) => client.getLastMessageId(ctx),
        getTavernRegexes: (ctx, query) => client.getTavernRegexes(ctx, query),
        replaceTavernRegexes: (ctx, scope, regexes) => client.replaceTavernRegexes(ctx, scope, regexes),
        formatAsTavernRegexedString: (ctx, req) => client.formatAsTavernRegexedString(ctx, req),
        generate: (ctx, config, onStreamToken) => client.bridgeGenerate(ctx, config, onStreamToken),
        generateRaw: (ctx, config, onStreamToken) => client.bridgeGenerateRaw(ctx, config, onStreamToken),
        stopGenerationById: (generationId) => client.stopGenerationById(generationId),
        stopAllGeneration: () => client.stopAllGeneration(),
        getContextSnapshot: async (ctx) => {
            const st = getState?.();
            return {
                name1: ctx.userName ?? 'User', name2: ctx.characterName ?? '', presetName: ctx.presetName ?? null,
                chatId: st?.stableChatId ?? ctx.stableChatId ?? null,
                lastMessageId: st ? (st.totalMessages > 0 ? st.totalMessages - 1 : st.messages.length - 1) : -1,
                chatVariables: (await client.getVariables(ctx, { scope: 'chat' })).variables,
            };
        },
        substituteParams: (ctx, text) => client.substituteParams(ctx, text),
        triggerSlash: async (ctx, command): Promise<TauriTavernSlashExecuteResult> => {
            const raw: unknown = await client.triggerSlash(ctx, command);
            const obj = isRecord(raw) ? raw : {};
            const mutatedChat = asBool(obj['mutatedChat']);
            const mutatedVariables = asBool(obj['mutatedVariables']);
            const mutatedWorldInfo = asBool(obj['mutatedWorldInfo']);
            if (mutatedChat) onMutated?.('chat');
            if (mutatedVariables) onMutated?.('variables');
            if (mutatedWorldInfo) onMutated?.('worldinfo');
            return {
                pipe: asStr(obj['pipe']), echoes: asStrArr(obj['echoes']),
                mutatedChat, mutatedVariables, mutatedWorldInfo, triggerRequested: asBool(obj['triggerRequested']),
                ...(isRecord(obj['chatVariables']) ? { chatVariables: obj['chatVariables'] } : {}),
                ...(isRecord(obj['globalVariables']) ? { globalVariables: obj['globalVariables'] } : {}),
            };
        },
        subscribeEvents: (type, handler) => {
            let bucket = subscribers.get(type);
            if (!bucket) { bucket = new Set(); subscribers.set(type, bucket); }
            bucket.add(handler);
            return () => { bucket.delete(handler); };
        },
        emitEvent,
        onMirrorSync: (listener) => { mirrorListeners.add(listener); return () => { mirrorListeners.delete(listener); }; },
        emitMirrorSync,
    });
}
