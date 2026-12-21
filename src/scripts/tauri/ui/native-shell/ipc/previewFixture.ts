import type {
    NativeAgentRunSummary, NativeAgentSessionSummary, NativeBranchStateNode,
    NativeChatMessage, NativeCommitGenerationMessageResult, NativeCompiledPiece,
    NativeCreateChatResult, NativeForkBranchResult, NativeGenerationResult,
    NativeGenerationStreamHandlers, NativePresetSummary, NativeScriptItem,
    NativeShellClient, NativeVariableSnapshot, NativeVariableTargetOption,
    NativeWorldEntry, NativeWorldEntryUpsertInput,
} from '../types.ts';
import { createPreviewManagementClient } from './managementClient.ts';
import { asBool, asNum, asStr, asStrArr, extractPresetNumbers, HTML_SANDBOX_RE, isRecord, normalizePresetApiId, stripPng } from './mappers.ts';
import {
    applyPreviewGenerationCommit, applyPreviewRegexRules, buildPreviewContextResult,
    buildPreviewStreamChunks, cloneValue, createPreviewFixtureState, deleteNestedPath,
    encodePreviewPngWithCard, estimateTokens, parsePreviewCharacterBytes, parseRangeIndices,
    renderSafeEjsPreview, resolveActiveStateId, searchPreviewWorldBooks, slugifyPreviewAvatar,
    validatePreviewGenerationCommit, type PreviewChatBucket, type PreviewFixtureState,
} from './previewSeedData.ts';

export type { PreviewFixtureState };
export { createPreviewFixtureState };
export type PreviewShellClientOptions = {
    longChatMessages?: number;
    emptyLibrary?: boolean;
    state?: PreviewFixtureState;
};

type ScopeBucket = { revision: number; variables: Record<string, unknown> };
type ScopeInfo = { scope: TauriTavernHelperVariableScope; scopeKey: string; stateId: string | null; bucket: PreviewChatBucket | null; resolvedMessageId: number | null; resolvedSwipeId: number | null };
type PendingPreviewCommit = { stableChatId: string; node: NativeBranchStateNode; nextVariables: Record<string, unknown> };

export function createPreviewShellClient(options: PreviewShellClientOptions = {}): NativeShellClient {
    const st = options.state ?? createPreviewFixtureState({
        ...(options.emptyLibrary !== undefined ? { emptyLibrary: options.emptyLibrary } : {}),
        ...(options.longChatMessages !== undefined ? { longChatMessages: options.longChatMessages } : {}),
    });
    const { characters, chats, worldBooks, rawWorldExtras, scopeStore, chatRevisions, regexStore, presets, scripts, agentProfiles, agentRuns, agentSessions, mcpServers } = st;
    const activeGenerations = new Set<string>();
    const cancelledGenerations = new Set<string>();
    const pendingPreviewCommits = new Map<string, PendingPreviewCommit>();
    const management = createPreviewManagementClient(st, {
        slugifyAvatar: slugifyPreviewAvatar, parseCharacterBytes: parsePreviewCharacterBytes,
        encodePngWithCard: encodePreviewPngWithCard, applyRegexRules: applyPreviewRegexRules,
    });

    const getChatRevision = (stableChatId: string): number => chatRevisions.get(stableChatId) ?? 1;
    const bumpChatRevision = (stableChatId: string): number => { const next = getChatRevision(stableChatId) + 1; chatRevisions.set(stableChatId, next); return next; };
    const ensureScope = (key: string): ScopeBucket => { let e = scopeStore.get(key); if (!e) { e = { revision: 0, variables: {} }; scopeStore.set(key, e); } return e; };

    const resolveBucket = (avatarOrCtx: string | TauriTavernHelperChatContext, fileName?: string): PreviewChatBucket => {
        if (typeof avatarOrCtx === 'string' && fileName) {
            const normalized = avatarOrCtx.endsWith('.png') ? avatarOrCtx : `${avatarOrCtx}.png`;
            const direct = chats.get(`${avatarOrCtx}::${fileName}`) ?? chats.get(`${normalized}::${fileName}`);
            if (direct) return direct;
        }
        if (typeof avatarOrCtx === 'object') {
            const ref = isRecord(avatarOrCtx.chatRef) ? avatarOrCtx.chatRef : null;
            const charId = ref && typeof ref['characterId'] === 'string' ? ref['characterId'] : '';
            const refFile = ref && typeof ref['fileName'] === 'string' ? ref['fileName'] : '';
            if (ref?.['kind'] === 'character' && charId && refFile) {
                const found = chats.get(`${charId.endsWith('.png') ? charId : `${charId}.png`}::${refFile}`);
                if (found) return found;
            }
            if (avatarOrCtx.stableChatId) for (const b of chats.values()) if (b.stableChatId === avatarOrCtx.stableChatId) return b;
        }
        const first = chats.values().next().value;
        if (!first) throw new Error('No preview chat available');
        return first;
    };

    const resolveScopeInfo = (ctx: TauriTavernHelperChatContext, opt?: Partial<NativeVariableTargetOption>): ScopeInfo => {
        const scope: TauriTavernHelperVariableScope = opt?.scope ?? 'chat';
        if (scope === 'global') return { scope, scopeKey: 'global', stateId: null, bucket: null, resolvedMessageId: null, resolvedSwipeId: null };
        if (scope === 'preset') return { scope, scopeKey: `preset:${ctx.presetName?.trim() || presets[0]?.name || 'default'}`, stateId: null, bucket: null, resolvedMessageId: null, resolvedSwipeId: null };
        if (scope === 'character') return { scope, scopeKey: `character:${stripPng(ctx.characterId?.trim() || 'lin-qinghe')}`, stateId: null, bucket: null, resolvedMessageId: null, resolvedSwipeId: null };
        if (scope === 'script') {
            const sid = opt?.scriptTarget?.id.trim() || ctx.scriptId?.trim() || '';
            if (!sid) throw new Error('script variable scope requires scriptTarget.id');
            return { scope, scopeKey: `script:${opt?.scriptTarget?.scope ?? ctx.scriptScopeKind ?? 'global'}:${opt?.scriptTarget?.ownerId ?? ctx.scriptOwnerId ?? ''}:${sid}`, stateId: null, bucket: null, resolvedMessageId: null, resolvedSwipeId: null };
        }
        if (scope === 'extension') {
            const extId = opt?.extensionId?.trim() || ctx.extensionId?.trim() || '';
            if (!extId) throw new Error('extension variable scope requires extensionId');
            return { scope, scopeKey: `extension:${extId}`, stateId: null, bucket: null, resolvedMessageId: null, resolvedSwipeId: null };
        }
        const bucket = resolveBucket(ctx);
        const msgId = opt?.messageId ?? (typeof ctx.messageId === 'number' ? ctx.messageId : Math.max(0, bucket.messages.length - 1));
        const swipeId = opt?.swipeId ?? ctx.swipeId ?? bucket.messages[msgId]?.swipeId ?? 0;
        if (scope === 'message') return { scope, scopeKey: `message:${bucket.stableChatId}:${msgId}:${swipeId}`, stateId: null, bucket, resolvedMessageId: msgId, resolvedSwipeId: swipeId };
        return { scope, scopeKey: `chat:${bucket.stableChatId}`, stateId: resolveActiveStateId(bucket.messages, opt?.messageId, opt?.swipeId), bucket, resolvedMessageId: msgId, resolvedSwipeId: swipeId };
    };

    const makeSnapshot = (info: ScopeInfo, entry: ScopeBucket, vars?: Record<string, unknown>): NativeVariableSnapshot => ({
        scope: info.scope, scopeKey: info.scopeKey, revision: entry.revision, variables: cloneValue(vars ?? entry.variables),
        stateId: info.stateId, resolvedMessageId: info.resolvedMessageId, resolvedSwipeId: info.resolvedSwipeId,
    });
    const mutateScope = (ctx: TauriTavernHelperChatContext, opt: Partial<NativeVariableTargetOption> | undefined, fn: (cur: Record<string, unknown>) => Record<string, unknown>): Promise<NativeVariableSnapshot> => {
        const info = resolveScopeInfo(ctx, opt);
        const entry = ensureScope(info.scopeKey);
        entry.variables = fn(cloneValue(entry.variables));
        entry.revision += 1;
        if (info.scope === 'chat' && info.bucket && info.stateId) {
            const node = info.bucket.states.find((s) => s.stateId === info.stateId);
            if (node) node.variables = cloneValue(entry.variables);
        }
        return Promise.resolve(makeSnapshot(info, entry));
    };
    const deleteChatMessages = (ctx: TauriTavernHelperChatContext, ids: number[]): Promise<{ deleted: number }> => {
        const bucket = resolveBucket(ctx);
        const sorted = [...new Set(ids)].filter((n) => Number.isInteger(n) && n >= 0 && n < bucket.messages.length).sort((a, b) => b - a);
        for (const idx of sorted) bucket.messages.splice(idx, 1);
        bucket.messages.forEach((m, idx) => { m.messageId = idx; });
        bucket.summary.messageCount = bucket.messages.length;
        bucket.summary.lastMessage = (bucket.messages[bucket.messages.length - 1]?.content ?? '').slice(0, 80);
        bucket.summary.updatedAtMs = Date.now();
        if (sorted.length > 0) bumpChatRevision(bucket.stableChatId);
        return Promise.resolve({ deleted: sorted.length });
    };
    const upsertWorldEntrySync = (bookName: string, input: NativeWorldEntryUpsertInput): NativeWorldEntry => {
        let book = worldBooks.get(bookName);
        if (!book) { book = { meta: { name: bookName, displayName: bookName, entryCount: 0, revision: 1, updatedAtMs: Date.now() }, entries: [] }; worldBooks.set(bookName, book); }
        const idx = book.entries.findIndex((e) => e.uid === input.uid);
        const prev = idx >= 0 ? book.entries[idx] : undefined;
        const entry: NativeWorldEntry = {
            bookName, uid: input.uid, displayOrder: input.displayOrder ?? prev?.displayOrder ?? (book.entries.length + 1) * 10,
            comment: input.comment, keys: input.keys.slice(), secondaryKeys: input.secondaryKeys ? input.secondaryKeys.slice() : (prev?.secondaryKeys ?? []),
            content: input.content, l1Card: input.l1Card ?? input.content.slice(0, 120), l1Source: input.l1Source ?? prev?.l1Source ?? 'manual',
            disabled: input.disabled ?? prev?.disabled ?? false, constant: input.constant ?? prev?.constant ?? false,
            position: input.position ?? prev?.position ?? 0, depth: input.depth ?? prev?.depth ?? 4,
            inclusionGroup: input.inclusionGroup ?? prev?.inclusionGroup ?? '', tokenCount: estimateTokens(input.content),
        };
        if (idx >= 0) book.entries[idx] = entry; else book.entries.push(entry);
        book.meta.entryCount = book.entries.length; book.meta.revision += 1; book.meta.updatedAtMs = Date.now();
        return cloneValue(entry);
    };
    const findScript = (scope: string, ownerId: string, id: string): NativeScriptItem => {
        const hit = scripts.find((s) => s.scopeKind === scope && s.ownerId === ownerId && s.id === id);
        if (!hit) throw new Error(`Script not found: ${scope}/${ownerId}/${id}`);
        return hit;
    };
    const runPreviewBridgeGenerate = async (
        kind: 'generate' | 'generate_raw',
        ctx: TauriTavernHelperChatContext,
        config?: Record<string, unknown>,
        onStreamToken?: (chunk: { generationId: string; token: string; fullText: string }) => void,
    ): Promise<{ generationId: string; text: string }> => {
        const explicitId = isRecord(config) ? asStr(config['generation_id'] ?? config['generationId']).trim() : '';
        const generationId = explicitId || `gen_${kind}_${Date.now()}_${st.seq++}`;
        const prompt = isRecord(config) ? asStr(config['user_input'] ?? config['prompt']).trim() : '';
        const shouldStream = isRecord(config) && asBool(config['should_stream'] ?? config['shouldStream'], false);
        const charName = ctx.characterName || '林清禾';
        const chunks = kind === 'generate_raw'
            ? [prompt ? `[raw] ${prompt}` : '[raw] Preview raw response', ' — completed.']
            : [`${charName}: `, prompt ? `已收到「${prompt.slice(0, 64)}」。` : '继续推进当前剧情。'];
        if (!shouldStream) return { generationId, text: chunks.join('') };
        activeGenerations.add(generationId);
        let fullText = '';
        try {
            for (const chunk of chunks) {
                if (cancelledGenerations.has(generationId)) break;
                await new Promise<void>((resolve) => { setTimeout(resolve, 15); });
                if (cancelledGenerations.has(generationId)) break;
                fullText += chunk;
                onStreamToken?.({ generationId, token: chunk, fullText });
            }
        } finally { activeGenerations.delete(generationId); cancelledGenerations.delete(generationId); }
        return { generationId, text: fullText };
    };

    return {
        ...management,
        mode: 'preview',
        attachScopedScriptRuntime: () => {},
        waitForReady: () => Promise.resolve(),
        listCharacters: () => Promise.resolve(cloneValue(characters)),
        listCharacterChats: (avatar) => Promise.resolve(Array.from(chats.values()).filter((b) => b.summary.characterAvatar === avatar).map((b) => cloneValue(b.summary))),
        loadChatMessages: (avatar, fileName, maxLines = 200) => {
            const bucket = resolveBucket(avatar, fileName);
            const limit = Math.max(1, Math.min(2000, Math.floor(maxLines)));
            const total = bucket.messages.length;
            const startIndex = Math.max(0, total - limit);
            return Promise.resolve({
                fileName: bucket.summary.fileName, characterAvatar: bucket.summary.characterAvatar, stableChatId: bucket.stableChatId,
                workspaceKey: bucket.workspaceKey, totalMessages: total, startIndex, hasMoreBefore: startIndex > 0, indexAuthoritative: true, chatRevision: getChatRevision(bucket.stableChatId),
                activeStateId: resolveActiveStateId(bucket.messages),
                messages: bucket.messages.slice(startIndex).map((m, offset) => ({ ...cloneValue(m), messageId: startIndex + offset })),
            });
        },
        createCharacterChat: (input): Promise<NativeCreateChatResult> => {
            const key = `${input.characterAvatar}::${input.fileName}`;
            if (chats.has(key)) return Promise.reject(new Error(`Chat '${input.fileName}' already exists`));
            const stableChatId = `chat_new_${Date.now()}_${st.seq++}`; const workspaceKey = `chat_preview_${stableChatId}`;
            const greeting = input.firstMes?.trim();
            const messages: NativeChatMessage[] = greeting ? [{ id: `${stableChatId}:floor-0`, messageId: 0, role: 'assistant', name: input.characterName, content: greeting, swipes: [greeting], swipeId: 0, swipeStateIds: [null], swipeReasonings: [null], sendDate: new Date().toISOString().slice(0, 16).replace('T', ' '), stateId: null, hasSandboxHtml: HTML_SANDBOX_RE.test(greeting) }] : [];
            chats.set(key, { stableChatId, workspaceKey, messages, states: [], summary: { fileName: input.fileName, characterAvatar: input.characterAvatar, lastMessage: (greeting ?? '').slice(0, 80), messageCount: messages.length, updatedAtMs: Date.now(), stableChatId } });
            const charObj = characters.find((c) => c.avatar === input.characterAvatar);
            if (charObj) charObj.chatCount = (charObj.chatCount ?? 0) + 1;
            scopeStore.set(`chat:${stableChatId}`, { revision: 1, variables: {} });
            return Promise.resolve({ fileName: input.fileName, stableChatId, workspaceKey, messageCount: messages.length });
        },
        forkChatBranch: (input): Promise<NativeForkBranchResult> => {
            if (input.sourceFileName === input.targetFileName) return Promise.reject(new Error('Branch targetFileName must differ from sourceFileName'));
            const targetKey = `${input.characterAvatar}::${input.targetFileName}`;
            if (chats.has(targetKey)) return Promise.reject(new Error(`Target branch chat '${input.targetFileName}' already exists`));
            const source = resolveBucket(input.characterAvatar, input.sourceFileName);
            if (input.upToMessageIndex < 0 || input.upToMessageIndex >= source.messages.length) return Promise.reject(new Error(`upToMessageIndex ${input.upToMessageIndex} out of bounds`));
            const keptMessages = cloneValue(source.messages.slice(0, input.upToMessageIndex + 1)).map((m, idx) => ({ ...m, messageId: idx }));
            const reachable = new Set<string>();
            const stateMap = new Map(source.states.map((s) => [s.stateId, s]));
            const collect = (sid: string | null | undefined) => { let cur = sid ?? null; while (cur && !reachable.has(cur)) { reachable.add(cur); cur = stateMap.get(cur)?.parentStateId ?? null; } };
            for (const m of keptMessages) { collect(m.stateId); m.swipeStateIds?.forEach(collect); }
            const forkedStates = source.states.filter((s) => reachable.has(s.stateId)).map((s) => cloneValue(s));
            const stableChatId = `chat_fork_${Date.now()}_${st.seq++}`; const workspaceKey = `chat_preview_${stableChatId}`;
            const activeStateId = resolveActiveStateId(keptMessages);
            const activeVars = forkedStates.find((s) => s.stateId === activeStateId)?.variables ?? ensureScope(`chat:${source.stableChatId}`).variables;
            chats.set(targetKey, { stableChatId, workspaceKey, messages: keptMessages, states: forkedStates, summary: { fileName: input.targetFileName, characterAvatar: input.characterAvatar, lastMessage: (keptMessages[keptMessages.length - 1]?.content ?? '').slice(0, 80), messageCount: keptMessages.length, updatedAtMs: Date.now(), stableChatId } });
            scopeStore.set(`chat:${stableChatId}`, { revision: 1, variables: cloneValue(activeVars) });
            return Promise.resolve({ fileName: input.targetFileName, stableChatId, workspaceKey, messageCount: keptMessages.length, activeStateId, forkedStateCount: forkedStates.length });
        },
        saveChatMessage: (ctx, messageId, content, swipes, swipeId) => {
            const bucket = resolveBucket(ctx); const msg = bucket.messages[messageId];
            if (msg) {
                msg.content = content;
                if (swipes) msg.swipes = swipes.slice(); else msg.swipes[msg.swipeId] = content;
                if (typeof swipeId === 'number' && swipeId >= 0 && swipeId < msg.swipes.length) {
                    msg.swipeId = swipeId;
                    msg.stateId = msg.swipeStateIds?.[swipeId] ?? msg.stateId ?? null;
                    const sr = msg.swipeReasonings?.[swipeId];
                    if (sr) msg.reasoning = sr; else delete msg.reasoning;
                    const node = bucket.states.find((s) => s.stateId === msg.stateId);
                    if (node && messageId === bucket.messages.length - 1) { const ce = ensureScope(`chat:${bucket.stableChatId}`); ce.variables = cloneValue(node.variables); ce.revision += 1; }
                }
                msg.hasSandboxHtml = HTML_SANDBOX_RE.test(content); bucket.summary.lastMessage = content.slice(0, 80); bucket.summary.updatedAtMs = Date.now(); bumpChatRevision(bucket.stableChatId);
            }
            return Promise.resolve();
        },
        createChatMessage: (ctx, message) => {
            const bucket = resolveBucket(ctx);
            bucket.messages.push({ id: `msg-${Date.now()}-${st.seq++}`, messageId: bucket.messages.length, role: message.role, name: message.name, content: message.content, swipes: [message.content], swipeId: 0, swipeStateIds: [null], swipeReasonings: [null], sendDate: message.sendDate, stateId: null, hasSandboxHtml: HTML_SANDBOX_RE.test(message.content) });
            bucket.summary.messageCount = bucket.messages.length; bucket.summary.lastMessage = message.content.slice(0, 80); bucket.summary.updatedAtMs = Date.now(); bumpChatRevision(bucket.stableChatId);
            return Promise.resolve();
        },
        deleteChatMessage: async (ctx, messageId) => { await deleteChatMessages(ctx, [messageId]); },
        deleteChatMessages,
        getChatMessagesRaw: (ctx, range, opts) => {
            const bucket = resolveBucket(ctx); const rf = typeof opts?.['role'] === 'string' ? opts['role'].toLowerCase() : 'all';
            return Promise.resolve(parseRangeIndices(range, bucket.messages.length).map((i) => bucket.messages[i]).filter((m): m is NativeChatMessage => Boolean(m) && (rf === 'all' || m?.role === rf)).map((m) => ({
                messageId: m.messageId, message_id: m.messageId, name: m.name, role: m.role, isUser: m.role === 'user', isSystem: Boolean(m.isSystem), isHidden: Boolean(m.isSystem), message: m.content, swipes: m.swipes.slice(), swipeId: m.swipeId, swipe_id: m.swipeId,
            })));
        },
        setChatMessagesRaw: (ctx, patches) => {
            const bucket = resolveBucket(ctx); const out: Record<string, unknown>[] = [];
            for (const p of patches) {
                const m = bucket.messages[asNum(p['messageId'] ?? p['message_id'], -1)];
                if (!m) continue;
                if (typeof p['message'] === 'string') { m.content = p['message']; m.swipes[m.swipeId] = p['message']; }
                if (typeof p['name'] === 'string') m.name = p['name'];
                if (Array.isArray(p['swipes'])) m.swipes = asStrArr(p['swipes']);
                if (typeof (p['swipeId'] ?? p['swipe_id']) === 'number') m.swipeId = asNum(p['swipeId'] ?? p['swipe_id'], m.swipeId);
                out.push({ messageId: m.messageId, name: m.name, role: m.role, message: m.content, swipes: m.swipes.slice(), swipeId: m.swipeId });
            }
            if (out.length > 0) bumpChatRevision(bucket.stableChatId);
            return Promise.resolve(out);
        },
        createChatMessagesRaw: (ctx, msgs) => {
            const bucket = resolveBucket(ctx); const out: Record<string, unknown>[] = [];
            for (const item of msgs) {
                const rr = asStr(item['role'], 'assistant').toLowerCase();
                const role: NativeChatMessage['role'] = rr === 'user' || rr === 'system' ? rr : 'assistant';
                const text = asStr(item['message']);
                const msg: NativeChatMessage = { id: `raw-${Date.now()}-${st.seq++}`, messageId: bucket.messages.length, role, name: asStr(item['name'], role === 'user' ? 'User' : 'Assistant'), content: text, swipes: [text], swipeId: 0, swipeStateIds: [null], swipeReasonings: [null], sendDate: new Date().toISOString().slice(0, 16).replace('T', ' '), stateId: null, hasSandboxHtml: HTML_SANDBOX_RE.test(text) };
                bucket.messages.push(msg); out.push({ messageId: msg.messageId, name: msg.name, role: msg.role, message: msg.content });
            }
            bucket.summary.messageCount = bucket.messages.length;
            if (out.length > 0) bumpChatRevision(bucket.stableChatId);
            return Promise.resolve(out);
        },
        getLastMessageId: (ctx) => Promise.resolve(resolveBucket(ctx).messages.length - 1),
        getTavernRegexes: (_ctx, q) => { const s = typeof q?.['scope'] === 'string' ? q['scope'] : ''; return Promise.resolve(cloneValue(s ? (regexStore[s] ?? []) : [...(regexStore['global'] ?? []), ...(regexStore['preset'] ?? []), ...(regexStore['scoped'] ?? [])])); },
        replaceTavernRegexes: (_ctx, scope, regexes) => { regexStore[scope] = cloneValue(regexes); return Promise.resolve(cloneValue(regexStore[scope])); },
        formatAsTavernRegexedString: (_ctx, req) => Promise.resolve(applyPreviewRegexRules(
            [...(regexStore['global'] ?? []), ...(regexStore['preset'] ?? []), ...(regexStore['scoped'] ?? [])],
            {
                text: asStr(req['text']),
                ...(typeof req['placement'] === 'number' ? { placement: req['placement'] } : {}),
                ...(typeof req['isMarkdown'] === 'boolean' ? { isMarkdown: req['isMarkdown'] } : {}),
                ...(typeof req['isPrompt'] === 'boolean' ? { isPrompt: req['isPrompt'] } : {}),
                ...(typeof req['depth'] === 'number' ? { depth: req['depth'] } : {}),
            },
        )),
        async streamChatCompletion(input, handlers: NativeGenerationStreamHandlers): Promise<NativeGenerationResult> {
            const bucket = resolveBucket(input.context);
            const generationId = `gen_preview_${Date.now()}_${st.seq++}`;
            activeGenerations.add(generationId); handlers.onStart?.(generationId);
            const charName = input.context.characterName || '林清禾';
            const snippet = input.userPrompt.trim().slice(0, 32) || '继续推进场景';
            const chatEntry = ensureScope(`chat:${bucket.stableChatId}`);
            const reasoning = `Preview Native Context Compiler (${input.mode ?? 'chat'}) 已加载 ${input.worldBooks?.length ?? 1} 本世界书，当前分支变量 ${Object.keys(chatEntry.variables).length} 项。`;
            handlers.onReasoning?.(reasoning);
            const chunks = buildPreviewStreamChunks(input.mode, charName, snippet);
            let fullText = ''; let cancelled = false;
            try {
                for (const chunk of chunks) {
                    if (cancelledGenerations.has(generationId)) { cancelled = true; break; }
                    await new Promise<void>((resolve) => { setTimeout(resolve, 20); });
                    if (cancelledGenerations.has(generationId)) { cancelled = true; break; }
                    fullText += chunk; handlers.onToken(chunk, fullText);
                }
            } finally { activeGenerations.delete(generationId); cancelledGenerations.delete(generationId); }
            if (cancelled) { pendingPreviewCommits.delete(generationId); return { status: 'cancelled', generationId, text: fullText, reasoning }; }
            const compiledPieces: NativeCompiledPiece[] = [
                { label: `Preset · ${input.presetName || 'TauriTavern RP Narrative v2'}`, segment: 'static_prefix', sourceKind: 'preset', tokens: 340, preview: 'Narrative Director system prefix.' },
                { label: `Chat History (${bucket.messages.length} msgs)`, segment: 'history', sourceKind: 'chat', tokens: estimateTokens(fullText), preview: snippet },
            ];
            if (input.mode === 'impersonate' || !fullText.trim()) {
                pendingPreviewCommits.delete(generationId);
                return { status: 'completed', generationId, text: fullText, reasoning, compiledPieces, totalTokens: 340 + estimateTokens(fullText) };
            }
            const prevAff = typeof chatEntry.variables['affection'] === 'number' ? chatEntry.variables['affection'] : 74;
            const nextVars: Record<string, unknown> = { ...chatEntry.variables, affection: Math.min(100, prevAff + 1) };
            const nextStateId = `st_preview_${bucket.states.length + 1}_${st.seq++}`;
            const parentStateId = input.mode === 'regenerate' && typeof input.upToMessageCount === 'number'
                ? (input.upToMessageCount > 0 ? resolveActiveStateId(bucket.messages, input.upToMessageCount - 1) : null)
                : resolveActiveStateId(bucket.messages);
            pendingPreviewCommits.set(generationId, {
                stableChatId: bucket.stableChatId,
                node: { stateId: nextStateId, parentStateId, runId: generationId, createdAtMs: Date.now(), variables: cloneValue(nextVars), sceneWorkingSet: { activeEntities: [charName], lastPrompt: snippet } },
                nextVariables: cloneValue(nextVars),
            });
            return { status: 'completed', generationId, text: fullText, reasoning, stateId: nextStateId, variables: cloneValue(nextVars), compiledPieces, totalTokens: 340 + estimateTokens(fullText) };
        },
        commitGenerationMessage: (input): Promise<NativeCommitGenerationMessageResult> => {
            try {
                const bucket = resolveBucket(input.characterAvatar, input.fileName);
                validatePreviewGenerationCommit(bucket, input);
                const pending = input.streamId ? pendingPreviewCommits.get(input.streamId) : undefined;
                if (input.streamId) pendingPreviewCommits.delete(input.streamId);
                let committedVars: Record<string, unknown> | undefined;
                let committedStateId: string | null = null;
                if (pending && pending.stableChatId === bucket.stableChatId) {
                    bucket.states.push(cloneValue(pending.node));
                    const chatEntry = ensureScope(`chat:${bucket.stableChatId}`);
                    chatEntry.variables = cloneValue(pending.nextVariables);
                    chatEntry.revision += 1;
                    committedVars = cloneValue(pending.nextVariables);
                    committedStateId = pending.node.stateId;
                }
                const effectiveStateId = committedStateId ?? (input.stateId?.trim() || null);
                const { messageId, swipeId } = applyPreviewGenerationCommit(bucket, input, effectiveStateId, `msg-${Date.now()}-${st.seq++}`);
                bumpChatRevision(bucket.stableChatId);
                return Promise.resolve({ messageId, swipeId, stateId: effectiveStateId, ...(committedVars ? { nextVariables: committedVars } : {}) });
            } catch (err) {
                return Promise.reject(err instanceof Error ? err : new Error(String(err)));
            }
        },
        discardPendingGenerationStream: (streamId) => { pendingPreviewCommits.delete(streamId); return Promise.resolve(); },
        bridgeGenerate: (ctx, config, onStreamToken) => runPreviewBridgeGenerate('generate', ctx, config, onStreamToken),
        bridgeGenerateRaw: (ctx, config, onStreamToken) => runPreviewBridgeGenerate('generate_raw', ctx, config, onStreamToken),
        cancelGeneration: (generationId) => {
            const active = activeGenerations.has(generationId);
            cancelledGenerations.add(generationId);
            pendingPreviewCommits.delete(generationId);
            return Promise.resolve({ stopped: active });
        },
        stopGenerationById: (generationId) => {
            const active = activeGenerations.has(generationId);
            cancelledGenerations.add(generationId);
            pendingPreviewCommits.delete(generationId);
            return Promise.resolve({ stoppedIds: active ? [generationId] : [] });
        },
        stopAllGeneration: () => {
            const stoppedIds = Array.from(activeGenerations);
            for (const id of stoppedIds) { cancelledGenerations.add(id); pendingPreviewCommits.delete(id); }
            return Promise.resolve({ stoppedIds });
        },
        listBranchStates: (avatar, fileName) => Promise.resolve(cloneValue(resolveBucket(avatar, fileName).states)),
        commitBranchState: (input) => {
            const bucket = resolveBucket(input.characterAvatar, input.fileName);
            const node: NativeBranchStateNode = { stateId: `st_fork_${Date.now()}_${st.seq++}`, parentStateId: input.parentStateId, runId: null, createdAtMs: Date.now(), variables: cloneValue(input.variables), sceneWorkingSet: cloneValue(input.sceneWorkingSet ?? {}) };
            bucket.states.push(node); const entry = ensureScope(`chat:${bucket.stableChatId}`); entry.variables = cloneValue(input.variables); entry.revision += 1;
            return Promise.resolve(cloneValue(node));
        },
        getVariables: (ctx, opt) => {
            const info = resolveScopeInfo(ctx, opt); const entry = ensureScope(info.scopeKey);
            if (info.scope === 'chat' && info.bucket && (opt?.messageId !== undefined || opt?.swipeId !== undefined)) {
                const node = info.bucket.states.find((s) => s.stateId === info.stateId);
                if (node) return Promise.resolve(makeSnapshot(info, entry, node.variables));
            }
            return Promise.resolve(makeSnapshot(info, entry));
        },
        replaceVariables: (ctx, vars, opt) => mutateScope(ctx, opt, () => cloneValue(vars)),
        insertOrAssignVariables: (ctx, vars, opt) => mutateScope(ctx, opt, (cur) => ({ ...cur, ...cloneValue(vars) })),
        deleteVariableAtomic: (ctx, path, opt) => mutateScope(ctx, opt, (cur) => { deleteNestedPath(cur, path); return cur; }),
        setVariable: (ctx, scope, key, value, opt) => mutateScope(ctx, { ...opt, scope }, (cur) => ({ ...cur, [key]: cloneValue(value) })),
        deleteVariable: (ctx, scope, key, opt) => mutateScope(ctx, { ...opt, scope }, (cur) => { deleteNestedPath(cur, key); return cur; }),
        getGlobalVariables: () => Promise.resolve(cloneValue(ensureScope('global').variables)),
        setGlobalVariables: (vars) => { const e = ensureScope('global'); e.variables = cloneValue(vars); e.revision += 1; return Promise.resolve(cloneValue(e.variables)); },
        listWorldBooks: () => Promise.resolve(Array.from(worldBooks.values(), (b) => cloneValue(b.meta))),
        listWorldEntries: (bookName) => Promise.resolve(cloneValue(worldBooks.get(bookName)?.entries ?? [])),
        upsertWorldEntry: (bookName, input) => Promise.resolve(upsertWorldEntrySync(bookName, input)),
        setLorebookEntriesRaw: (bookName, entries) => {
            const book = worldBooks.get(bookName);
            return Promise.resolve(entries.map((raw) => {
                const uid = asNum(raw['uid'], Date.now() + st.seq++);
                const prev = book?.entries.find((e) => e.uid === uid);
                const mergedRaw = { ...(rawWorldExtras.get(`${bookName}#${uid}`) ?? {}), ...cloneValue(raw) };
                rawWorldExtras.set(`${bookName}#${uid}`, mergedRaw);
                const updated = upsertWorldEntrySync(bookName, {
                    uid, comment: asStr(raw['comment'], prev?.comment ?? ''), keys: raw['keys'] !== undefined || raw['key'] !== undefined ? asStrArr(raw['keys'] ?? raw['key']) : (prev?.keys ?? []),
                    content: asStr(raw['content'], prev?.content ?? ''),
                    ...(typeof raw['disabled'] === 'boolean' ? { disabled: raw['disabled'] } : (typeof raw['enabled'] === 'boolean' ? { disabled: !raw['enabled'] } : {})),
                    ...(typeof raw['constant'] === 'boolean' ? { constant: raw['constant'] } : {}),
                });
                return { ...mergedRaw, ...updated };
            }));
        },
        createLorebookEntriesRaw: (bookName, entries) => Promise.resolve(entries.map((raw) => {
            const uid = asNum(raw['uid'], 1000 + st.seq++);
            rawWorldExtras.set(`${bookName}#${uid}`, cloneValue(raw));
            return { ...cloneValue(raw), ...upsertWorldEntrySync(bookName, { uid, comment: asStr(raw['comment']), keys: asStrArr(raw['keys'] ?? raw['key']), content: asStr(raw['content']), disabled: asBool(raw['disabled'], raw['enabled'] === false), constant: asBool(raw['constant'], false) }) };
        })),
        deleteWorldEntry: (bookName, uid) => { const b = worldBooks.get(bookName); if (b) { b.entries = b.entries.filter((e) => e.uid !== uid); b.meta.entryCount = b.entries.length; b.meta.revision += 1; } return Promise.resolve(); },
        deleteLorebookEntriesRaw: (bookName, uids) => {
            const b = worldBooks.get(bookName); if (!b) return Promise.resolve({ deleted: 0 });
            const target = new Set(uids); const before = b.entries.length;
            b.entries = b.entries.filter((e) => !target.has(e.uid)); b.meta.entryCount = b.entries.length; b.meta.revision += 1;
            return Promise.resolve({ deleted: before - b.entries.length });
        },
        searchWorldInfo: (query, opts) => Promise.resolve(searchPreviewWorldBooks(worldBooks, query, opts)),
        syncWorldBookGraph: (bookName) => Promise.resolve({ synced: true, summary: `Graph edges rebuilt for ${bookName} (preview)` }),
        syncWorldBookVectors: (bookName) => Promise.resolve({ synced: true, summary: `Vector embeddings refreshed for ${bookName} (preview)` }),
        listPresets: () => Promise.resolve(cloneValue(presets)),
        savePreset: (presetType, name, rawJson) => {
            const apiId = normalizePresetApiId(presetType);
            const summary: NativePresetSummary = { presetType: apiId, name, rawJson, ...extractPresetNumbers(rawJson) };
            const idx = presets.findIndex((p) => p.presetType === apiId && p.name === name);
            if (idx >= 0) presets[idx] = summary; else presets.push(summary);
            return Promise.resolve(cloneValue(summary));
        },
        deletePreset: (presetType, name) => { const apiId = normalizePresetApiId(presetType); const i = presets.findIndex((p) => p.presetType === apiId && p.name === name); if (i >= 0) presets.splice(i, 1); return Promise.resolve(); },
        previewEjsTemplate: (input) => {
            const vars = chats.size > 0 ? ensureScope(`chat:${resolveBucket(input.stableChatId ? { stableChatId: input.stableChatId } : {}).stableChatId}`).variables : {};
            const ev = renderSafeEjsPreview(input.source, vars, input.characterName ?? '林清禾');
            return Promise.resolve({ renderedText: ev.rendered, durationMs: 2, diagnostics: ev.diagnostics, injects: [], mutations: ev.mutations, totalTokens: estimateTokens(ev.rendered) });
        },
        compileContextPreview: (input) => Promise.resolve(buildPreviewContextResult(resolveBucket(input.characterAvatar, input.fileName), input)),
        listScripts: (ctx) => {
            const pn = ctx.presetName ?? 'TauriTavern RP Narrative v2'; const stem = stripPng(ctx.characterId ?? 'lin-qinghe');
            return Promise.resolve(cloneValue(scripts.filter((s) => s.scopeKind === 'global' || (s.scopeKind === 'preset' && (!pn || s.ownerId === pn)) || (s.scopeKind === 'character' && (!stem || s.ownerId === stem)))));
        },
        approveScript: (target) => {
            const hit = findScript(target.scope, target.ownerId, target.id);
            if (target.expectedSha256 && target.expectedSha256 !== hit.contentSha256) return Promise.reject(new Error(`SHA-256 mismatch for script ${target.id}`));
            hit.approvedSha256 = hit.contentSha256; hit.updatedAtMs = Date.now(); return Promise.resolve(cloneValue(hit));
        },
        revokeScriptApproval: (target) => { const h = findScript(target.scope, target.ownerId, target.id); h.approvedSha256 = null; h.updatedAtMs = Date.now(); return Promise.resolve(cloneValue(h)); },
        toggleScriptEnabled: (target, enabled) => { const h = findScript(target.scope, target.ownerId, target.id); h.enabled = enabled; h.effectiveEnabled = enabled; h.updatedAtMs = Date.now(); return Promise.resolve(cloneValue(h)); },
        triggerScriptButton: (ctx, target, buttonName) => {
            const hit = findScript(target.scope, target.ownerId, target.id);
            if (!hit.enabled || hit.approvedSha256 !== hit.contentSha256) return Promise.reject(new Error(`Script "${hit.name}" must be approved and enabled before running.`));
            const entry = ensureScope(`chat:${resolveBucket(ctx).stableChatId}`);
            if (buttonName.includes('1d100')) { entry.variables = { ...entry.variables, lastRoll: 28 }; entry.revision += 1; return Promise.resolve({ summary: `${hit.name}: 检定 1d100 = 28 (困难成功)`, variables: cloneValue(entry.variables) }); }
            entry.variables = { ...entry.variables, lastScriptAction: `${hit.id}:${buttonName}` }; entry.revision += 1;
            return Promise.resolve({ summary: `${hit.name} 已执行按钮「${buttonName}」`, variables: cloneValue(entry.variables) });
        },
        listAgentProfiles: () => Promise.resolve(cloneValue(agentProfiles)),
        listAgentRuns: () => Promise.resolve(cloneValue(agentRuns)),
        listAgentSessions: () => Promise.resolve(cloneValue(agentSessions)),
        createAgentSession: () => { const c: NativeAgentSessionSummary = { sessionId: `session_preview_${Date.now()}_${st.seq++}`, title: 'New Session', updatedAtMs: Date.now(), messageCount: 0, status: 'idle' }; agentSessions.unshift(c); return Promise.resolve(cloneValue(c)); },
        startAgentSessionRun: (sessionId, prompt) => {
            const s = agentSessions.find((x) => x.sessionId === sessionId);
            if (!s) return Promise.reject(new Error(`Agent session not found: ${sessionId}`));
            s.messageCount += 2; s.updatedAtMs = Date.now();
            if (s.title === 'New Session' && prompt.trim()) s.title = prompt.trim().slice(0, 60);
            const run: NativeAgentRunSummary = { runId: `run_session_${Date.now()}_${st.seq++}`, profileId: 'story-director', status: 'completed', createdAtMs: Date.now(), summary: `Session ${sessionId}: ${prompt.trim().slice(0, 48)}` };
            agentRuns.unshift(run); return Promise.resolve(cloneValue(run));
        },
        listMcpServers: () => Promise.resolve(cloneValue(mcpServers)),
        toggleMcpServer: (id, enabled) => { const s = mcpServers.find((x) => x.id === id); if (!s) return Promise.reject(new Error(`MCP server not found: ${id}`)); s.enabled = enabled; s.status = enabled ? 'active' : 'paused'; return Promise.resolve(cloneValue(s)); },
        getSettings: () => Promise.resolve(cloneValue(st.settings)),
        updateSettings: (patch) => { st.settings = { ...st.settings, ...patch }; return Promise.resolve(cloneValue(st.settings)); },
        triggerSlash: (ctx, cmd) => Promise.resolve({ pipe: cmd.replace(/^\/echo\s+/iu, ''), echoes: [`[preview slash] ${cmd}`], mutatedChat: false, mutatedVariables: false, mutatedWorldInfo: false, triggerRequested: false, chatVariables: chats.size > 0 ? cloneValue(ensureScope(`chat:${resolveBucket(ctx).stableChatId}`).variables) : {}, globalVariables: cloneValue(ensureScope('global').variables) }),
        substituteParams: (ctx, text) => Promise.resolve(text.replaceAll('{{char}}', ctx.characterName || '林清禾').replaceAll('{{user}}', ctx.userName || '调查员')),
    };
}
