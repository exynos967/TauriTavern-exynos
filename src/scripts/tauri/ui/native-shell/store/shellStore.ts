import { createGenerationController } from './generationController.ts';
import {
    appendWarnings, buildIsolatedChatContext, buildScopeBucketKey, createInitialState,
    deriveScriptRuntimeSnapshot, detectSandboxHtml, EMPTY_CHAT_RESET, isScriptExecutable,
    normalizeChatMessages, normalizeScopeOption, resolveSwipeIndex, stripPng, toErrorMessage,
    toScopedBucket,
} from './storeHelpers.ts';
import type {
    NativeChatMessage, NativeScriptItem, NativeShellClient, NativeShellState, NativeShellStore,
    NativeVariableSnapshot, NativeVariableTargetOption, ScopedScriptViolation, ScopedVariableBucket,
} from '../types.ts';

export { buildScopeBucketKey, deriveScriptRuntimeSnapshot, detectSandboxHtml, isScriptExecutable } from './storeHelpers.ts';

export function createNativeShellStore(client: NativeShellClient): NativeShellStore {
    let state = createInitialState(client);
    let violations: ScopedScriptViolation[] = [];
    let sessionRevision = 0; let messageMutationEpoch = 0; let hydrateSeq = 0; let worldBookRevision = 0;
    let scriptsReqSeq = 0; let ejsReqSeq = 0; let ctxPreviewReqSeq = 0; let worldSearchReqSeq = 0;
    let bootstrapPromise: Promise<void> | null = null;
    let mutationQueue: Promise<void> = Promise.resolve();
    let activeMutationCount = 0; let lastReloadErr: unknown = null;
    const inFlightDeleteIds = new Set<number>();
    const listeners = new Set<() => void>();

    const patch = (partial: Partial<NativeShellState>) => { state = { ...state, ...partial }; for (const fn of Array.from(listeners)) fn(); };
    const assertAuthoritativeIndex = (action: string) => { if (!state.indexAuthoritative || state.needsChatReload) throw new Error(`Cannot ${action}: chat requires reload before modifying floors.`); };

    const runSerializedChatMutation = <T,>(action: string, fn: () => Promise<T>, options?: { structural?: boolean }): Promise<T> => {
        if (!state.indexAuthoritative || state.needsChatReload) return Promise.reject(new Error(`Cannot ${action}: chat requires reload before modifying floors.`));
        if (state.isGenerating) return Promise.reject(new Error(`Cannot ${action} while a generation is in progress.`));
        const capturedRev = sessionRevision; const capturedEpoch = messageMutationEpoch;
        const capturedAvatar = state.selectedCharacterAvatar; const capturedFile = state.selectedChatFile;
        activeMutationCount += 1;
        if (!state.isMutatingMessages) patch({ isMutatingMessages: true });
        const exec = async (): Promise<T> => {
            try {
                if (sessionRevision !== capturedRev) throw new Error(`Cannot ${action}: chat structure changed while queued. Reload or retry against the latest floor index.`);
                assertAuthoritativeIndex(action);
                if (messageMutationEpoch !== capturedEpoch) throw new Error(`Cannot ${action}: chat structure changed while queued. Reload or retry against the latest floor index.`);
                if (state.isGenerating) throw new Error(`Cannot ${action} while a generation is in progress.`);
                const result = await fn();
                if (options?.structural && sessionRevision === capturedRev) {
                    messageMutationEpoch += 1; hydrateSeq += 1;
                    patch({ indexAuthoritative: false });
                    if (capturedAvatar && capturedFile) {
                        let applied = false;
                        try { applied = await hydrateChat(capturedAvatar, capturedFile, capturedRev, messageMutationEpoch); } catch (reloadErr) {
                            lastReloadErr = reloadErr;
                            if (sessionRevision === capturedRev) patch({ indexAuthoritative: false, needsChatReload: true, error: `Chat updated, but reload failed: ${toErrorMessage(reloadErr)}` });
                            throw reloadErr;
                        }
                        if (!applied && sessionRevision === capturedRev) {
                            const err = new Error('Chat updated, but reload was superseded before applying authoritative indices.');
                            lastReloadErr = err;
                            patch({ indexAuthoritative: false, needsChatReload: true, error: err.message });
                            throw err;
                        }
                    }
                }
                return result;
            } finally {
                activeMutationCount = Math.max(0, activeMutationCount - 1);
                if (activeMutationCount === 0 && state.isMutatingMessages) patch({ isMutatingMessages: false });
            }
        };
        const next = mutationQueue.then(exec, exec);
        mutationQueue = next.then(() => undefined, () => undefined);
        return next;
    };

    const buildIsolatedContext = (avatar: string | null, fileName: string | null, stableChatId: string | null, lastMessageId: number | null) =>
        buildIsolatedChatContext(state, avatar, fileName, stableChatId, lastMessageId);
    const buildChatContext = (): TauriTavernHelperChatContext => {
        const lastMsg = state.messages[state.messages.length - 1];
        return buildIsolatedContext(state.selectedCharacterAvatar, state.selectedChatFile, state.stableChatId, lastMsg ? lastMsg.messageId : null);
    };
    const activeWorldBooksForChar = (): string[] => {
        const wb = state.characters.find((c) => c.avatar === state.selectedCharacterAvatar)?.worldBook;
        const list = wb ? [wb] : [];
        if (state.selectedWorldBook && !list.includes(state.selectedWorldBook)) list.push(state.selectedWorldBook);
        return list;
    };
    const updateScripts = (nextScripts: NativeScriptItem[], statusMessage?: string) => patch({
        scripts: nextScripts, scriptRuntimeSnapshot: deriveScriptRuntimeSnapshot(nextScripts, violations),
        ...(statusMessage !== undefined ? { statusMessage } : {}),
    });
    const applyVariableSnapshot = (option: NativeVariableTargetOption, ctx: TauriTavernHelperChatContext, snap: NativeVariableSnapshot) => {
        const bucketKey = buildScopeBucketKey(option, ctx);
        const nextPatch: Partial<NativeShellState> = { scopedVariables: { ...state.scopedVariables, [bucketKey]: toScopedBucket(snap) } };
        if (option.scope === 'global') nextPatch.globalVariables = snap.variables;
        else if (option.scope === 'chat') { nextPatch.chatVariables = snap.variables; if (snap.stateId !== null) nextPatch.activeStateId = snap.stateId; }
        patch(nextPatch);
    };

    const hydrateChat = async (avatar: string, fileName: string, expectedRev: number, expectedMutationEpoch?: number): Promise<boolean> => {
        const myHydrateSeq = ++hydrateSeq; const myMutationEpoch = expectedMutationEpoch ?? messageMutationEpoch;
        const isHydrateValid = (incomingRev?: number): boolean => sessionRevision === expectedRev && hydrateSeq === myHydrateSeq && messageMutationEpoch === myMutationEpoch
            && !(typeof incomingRev === 'number' && incomingRev > 0 && state.selectedCharacterAvatar === avatar && state.selectedChatFile === fileName && state.chatRevision > 0 && incomingRev < state.chatRevision);
        const payload = await client.loadChatMessages(avatar, fileName);
        if (!isHydrateValid(payload.chatRevision)) return false;
        const messages = normalizeChatMessages(payload.messages);
        const lastMsg = messages[messages.length - 1];
        const chatCtx = buildIsolatedContext(avatar, fileName, payload.stableChatId, lastMsg ? lastMsg.messageId : null);
        const seq = ++scriptsReqSeq;
        const [branchRes, varsRes, scriptsRes] = await Promise.allSettled([
            client.listBranchStates(avatar, fileName, payload.stableChatId, payload.workspaceKey),
            client.getVariables(chatCtx, { scope: 'chat' }),
            client.listScripts(chatCtx),
        ]);
        if (!isHydrateValid(payload.chatRevision)) return false;
        const warnings: string[] = [];
        const branchStates = branchRes.status === 'fulfilled' ? branchRes.value : (warnings.push(`branchStates: ${toErrorMessage(branchRes.reason)}`), []);
        const chatKey = buildScopeBucketKey({ scope: 'chat' }, chatCtx);
        const varsOk = varsRes.status === 'fulfilled'; const varsErr = varsOk ? '' : toErrorMessage(varsRes.reason);
        if (!varsOk) warnings.push(`chatVariables: ${varsErr}`);
        const chatVariables = varsOk ? varsRes.value.variables : {}; const varsStateId = varsOk ? varsRes.value.stateId : null;
        const chatBucket: ScopedVariableBucket = varsOk ? toScopedBucket(varsRes.value) : { scope: 'chat', scopeKey: chatKey, revision: 0, variables: {}, stateId: null, error: varsErr, loaded: false };
        const scripts = scriptsRes.status === 'fulfilled' ? scriptsRes.value : (warnings.push(`scripts: ${toErrorMessage(scriptsRes.reason)}`), []);
        const scriptPatch = scriptsReqSeq === seq ? { scripts, scriptRuntimeSnapshot: deriveScriptRuntimeSnapshot(scripts, violations) } : {};
        patch({
            selectedCharacterAvatar: avatar, selectedChatFile: fileName, stableChatId: payload.stableChatId, workspaceKey: payload.workspaceKey,
            totalMessages: payload.totalMessages, startIndex: payload.startIndex, hasMoreBefore: payload.hasMoreBefore, indexAuthoritative: payload.indexAuthoritative, chatRevision: payload.chatRevision ?? 0,
            messages, branchStates, activeStateId: payload.activeStateId ?? varsStateId ?? branchStates[branchStates.length - 1]?.stateId ?? null,
            chatVariables, scopedVariables: { [chatKey]: chatBucket }, ...scriptPatch,
            ...(warnings.length > 0 ? { bootstrapWarnings: appendWarnings(state.bootstrapWarnings, warnings) } : {}),
            canRetryLastMessage: false, needsChatReload: false, error: null,
        });
        return true;
    };

    const genCtrl = createGenerationController({
        client, getState: () => state, patch, getSessionRevision: () => sessionRevision, buildChatContext, activeWorldBooksForChar,
        hydrateChat: async (a, f, r) => { if (!(await hydrateChat(a, f, r)) && sessionRevision === r) throw new Error('Reload was superseded before applying authoritative indices.'); },
        detectSandboxHtml, toErrorMessage,
    });
    const bumpSessionRevision = (): number => { sessionRevision += 1; messageMutationEpoch += 1; hydrateSeq += 1; genCtrl.invalidateActiveSession(); return sessionRevision; };
    const run = async <T,>(fn: () => Promise<T>): Promise<T> => { try { return await fn(); } catch (err) { if (err === lastReloadErr) lastReloadErr = null; else patch({ error: toErrorMessage(err) }); throw err; } };
    const openNewlyPersistedChat = async (avatar: string, fileName: string, statusMessage: string) => {
        const rev = bumpSessionRevision();
        patch({ ...EMPTY_CHAT_RESET, selectedCharacterAvatar: avatar, selectedChatFile: fileName });
        const chats = await client.listCharacterChats(avatar);
        if (sessionRevision !== rev) return;
        patch({ chats }); await hydrateChat(avatar, fileName, rev);
        if (sessionRevision === rev) patch({ statusMessage });
    };
    const refreshChatsInBackground = async (avatar: string, statusMessage: string) => {
        if (state.selectedCharacterAvatar === avatar) {
            const bgRev = sessionRevision; const chats = await client.listCharacterChats(avatar).catch(() => null);
            if (chats && state.selectedCharacterAvatar === avatar && sessionRevision === bgRev) { patch({ chats, statusMessage }); return; }
        }
        patch({ statusMessage });
    };
    const fetchBookEntries = async (bookName: string, wbRev: number, extra: Partial<NativeShellState>, rethrow: boolean) => {
        try {
            const worldEntries = await client.listWorldEntries(bookName);
            if (worldBookRevision === wbRev) patch({ ...extra, selectedWorldBook: bookName, worldEntries, worldBookError: null });
        } catch (err) {
            if (worldBookRevision === wbRev) patch({ ...extra, selectedWorldBook: bookName, worldEntries: [], worldBookError: toErrorMessage(err) });
            if (rethrow) throw err;
        }
    };
    const refreshWorldBookAfterMutation = async (bookName: string, statusMessage: string) => {
        const worldBooks = await client.listWorldBooks();
        if (state.selectedWorldBook === bookName) {
            const wbRev = ++worldBookRevision;
            const worldEntries = await client.listWorldEntries(bookName);
            if (worldBookRevision === wbRev && state.selectedWorldBook === bookName) { patch({ worldBooks, worldEntries, worldBookError: null, statusMessage }); return; }
        }
        patch({ worldBooks, statusMessage });
    };
    const deleteFloorsLocked = <T,>(action: string, ids: number[], exec: () => Promise<T>): Promise<T> => run(() => {
        assertAuthoritativeIndex(action);
        for (const id of ids) if (inFlightDeleteIds.has(id)) return Promise.reject(new Error(`Delete for floor #${id} is already in progress.`));
        const snaps = ids.map((id) => {
            const found = state.messages.find((m) => m.messageId === id);
            if (!found) throw new Error(`Message #${id} not found`);
            return { messageId: id, id: found.id };
        });
        if (state.isGenerating) return Promise.reject(new Error(`Cannot ${action} while a generation is in progress.`));
        for (const id of ids) inFlightDeleteIds.add(id);
        return runSerializedChatMutation(action, async () => {
            assertAuthoritativeIndex(action);
            for (const s of snaps) if (state.messages.find((m) => m.messageId === s.messageId)?.id !== s.id) throw new Error(`Floor #${s.messageId} shifted before delete could execute.`);
            return await exec();
        }, { structural: true }).finally(() => { for (const id of ids) inFlightDeleteIds.delete(id); });
    });
    const mutateVariable = (scope: TauriTavernHelperVariableScope, option: Partial<NativeVariableTargetOption> | undefined, exec: (ctx: TauriTavernHelperChatContext) => Promise<NativeVariableSnapshot>) =>
        run(async () => {
            const targetOption = normalizeScopeOption(scope, option);
            const rev = sessionRevision; const ctx = buildChatContext();
            const snap = await exec(ctx);
            if (scope === 'global' || sessionRevision === rev) applyVariableSnapshot(targetOption, ctx, snap);
        });
    const mutateScript = (statusMessage: string, exec: () => Promise<unknown>) => run(async () => {
        const rev = sessionRevision; await exec(); const seq = ++scriptsReqSeq;
        const next = await client.listScripts(buildChatContext());
        if (sessionRevision === rev && scriptsReqSeq === seq) updateScripts(next, statusMessage);
    });

    const store: NativeShellStore = {
        client,
        getSnapshot: () => state,
        subscribe: (listener) => { listeners.add(listener); return () => { listeners.delete(listener); }; },
        bootstrap() {
            if (bootstrapPromise) return bootstrapPromise;
            if (state.bootstrapStatus === 'ready' || state.bootstrapStatus === 'degraded') return Promise.resolve();
            bootstrapPromise = (async () => {
                const warnings: string[] = [];
                const soft = async <T,>(label: string, fn: () => Promise<T>, fallback: T): Promise<T> => {
                    try { return await fn(); } catch (err) { warnings.push(`${label}: ${toErrorMessage(err)}`); return fallback; }
                };
                patch({ loading: true, bootstrapStatus: 'loading', bootstrapWarnings: [], error: null });
                try {
                    await client.waitForReady();
                    const characters = await client.listCharacters();
                    const [worldBooks, presets, globalVariables, agentProfiles, agentRuns, agentSessions, mcpServers, llmConnections, syncStatus, settings] = await Promise.all([
                        soft('worldBooks', () => client.listWorldBooks(), []), soft('presets', () => client.listPresets(), []),
                        soft('globalVariables', () => client.getGlobalVariables(), {}), soft('agentProfiles', () => client.listAgentProfiles(), []),
                        soft('agentRuns', () => client.listAgentRuns(), []), soft('agentSessions', () => client.listAgentSessions(), []),
                        soft('mcpServers', () => client.listMcpServers(), []), soft('llmConnections', () => client.listLlmConnections(), []),
                        soft('syncStatus', () => client.getSyncStatus(), state.syncStatus), soft('settings', () => client.getSettings(), state.settings),
                    ]);
                    if (syncStatus.queryError) warnings.push(`sync: ${syncStatus.queryError}`);
                    const firstChar = characters[0];
                    const firstPreset = presets.find((p) => p.presetType === 'openai') ?? presets[0];
                    const firstBook = (firstChar?.worldBook && worldBooks.some((b) => b.name === firstChar.worldBook)) ? firstChar.worldBook : (worldBooks[0]?.name ?? null);
                    let worldBookError: string | null = null;
                    const worldEntries = firstBook ? await client.listWorldEntries(firstBook).catch((err: unknown) => {
                        worldBookError = toErrorMessage(err); warnings.push(`worldEntries(${firstBook}): ${worldBookError}`); return [];
                    }) : [];
                    patch({
                        characters, worldBooks, selectedWorldBook: firstBook, worldBookError, worldEntries, presets,
                        selectedPresetType: firstPreset?.presetType ?? 'openai', selectedPresetName: firstPreset?.name ?? null,
                        selectedConnectionId: null, globalVariables, agentProfiles, agentRuns,
                        agentSessions, selectedAgentSessionId: agentSessions[0]?.sessionId ?? null, mcpServers, llmConnections, syncStatus, settings,
                    });
                    const rev = bumpSessionRevision();
                    const chats = firstChar ? await soft('chats', () => client.listCharacterChats(firstChar.avatar), []) : [];
                    if (firstChar && sessionRevision === rev) patch({ selectedCharacterAvatar: firstChar.avatar, chats });
                    if (firstChar && chats[0]) { try { await hydrateChat(firstChar.avatar, chats[0].fileName, rev); } catch (err) { warnings.push(`chat(${chats[0].fileName}): ${toErrorMessage(err)}`); } }
                    else if (sessionRevision === rev) { const scripts = await soft('scripts', () => client.listScripts(buildIsolatedContext(firstChar?.avatar ?? null, null, null, null)), []); if (sessionRevision === rev) updateScripts(scripts); }
                    const allWarnings = appendWarnings(state.bootstrapWarnings, warnings);
                    const status = allWarnings.length > 0 ? 'degraded' : 'ready';
                    patch({
                        ready: true, loading: false, bootstrapStatus: status, bootstrapWarnings: allWarnings,
                        statusMessage: status === 'degraded' ? `Bootstrapped with ${allWarnings.length} warning(s)` : (client.mode === 'preview' ? 'Browser Preview Ready' : 'Native Rust IPC Connected'),
                    });
                } catch (err) {
                    patch({ ready: false, loading: false, bootstrapStatus: 'failed', bootstrapWarnings: appendWarnings(state.bootstrapWarnings, warnings), error: toErrorMessage(err) });
                } finally { bootstrapPromise = null; }
            })();
            return bootstrapPromise;
        },
        setView: (view) => patch({ activeView: view }),
        setRightTab: (tab) => patch({ rightTab: tab, rightDrawerOpen: true }),
        toggleLeftDrawer: () => patch({ leftDrawerOpen: !state.leftDrawerOpen }),
        toggleRightDrawer: () => patch({ rightDrawerOpen: !state.rightDrawerOpen }),
        setTheme: (theme) => patch({ theme }),
        selectConnection: (connectionId) => patch({ selectedConnectionId: connectionId }),
        selectModelId: (modelId) => patch({ selectedModelId: modelId }),
        runSerializedChatMutation,
        setRuntimeHostStatus: (status) => patch({ runtimeHostStatus: { ...status, registeredToolIds: status.registeredToolIds.slice() } }),
        reportRuntimeWarning: (warning) => { const trimmed = warning.trim(); if (trimmed) patch({ bootstrapWarnings: appendWarnings(state.bootstrapWarnings, [trimmed]), statusMessage: trimmed }); },
        selectCharacter: (avatar) => run(async () => {
            const target = state.characters.find((c) => c.avatar === avatar);
            if (!target) throw new Error(`Character not found: ${avatar}`);
            const rev = bumpSessionRevision();
            patch({ ...EMPTY_CHAT_RESET, selectedCharacterAvatar: avatar, chats: [] });
            const chats = await client.listCharacterChats(avatar);
            if (sessionRevision !== rev) return;
            patch({ selectedCharacterAvatar: avatar, chats });
            if (chats[0]) await hydrateChat(avatar, chats[0].fileName, rev);
            else { const seq = ++scriptsReqSeq; const scripts = await client.listScripts(buildIsolatedContext(avatar, null, null, null)).catch(() => []); if (sessionRevision === rev && scriptsReqSeq === seq) updateScripts(scripts); }
            if (sessionRevision === rev && target.worldBook && state.worldBooks.some((b) => b.name === target.worldBook)) await store.selectWorldBook(target.worldBook).catch(() => {});
        }),
        selectChat: (fileName) => run(async () => {
            const avatar = state.selectedCharacterAvatar ?? state.characters[0]?.avatar;
            if (!avatar) throw new Error('No character selected');
            const rev = bumpSessionRevision();
            patch({ ...EMPTY_CHAT_RESET, selectedCharacterAvatar: avatar, selectedChatFile: fileName });
            await hydrateChat(avatar, fileName, rev);
        }),
        createNewChat: (fileName) => run(async () => {
            const avatar = state.selectedCharacterAvatar; const charObj = state.characters.find((c) => c.avatar === avatar);
            if (!avatar || !charObj) throw new Error('Select a character before creating a new chat');
            const capturedRev = sessionRevision;
            const raw = (fileName?.trim() || `${stripPng(avatar)}-${Date.now()}`).replace(/[^a-zA-Z0-9._@\u4e00-\u9fff-]/gu, '_');
            const created = await client.createCharacterChat({ characterAvatar: avatar, characterName: charObj.name, fileName: raw.endsWith('.jsonl') ? raw : `${raw}.jsonl`, ...(charObj.firstMes ? { firstMes: charObj.firstMes } : {}) });
            if (sessionRevision !== capturedRev) { await refreshChatsInBackground(avatar, `Created chat "${created.fileName}" in background`); return; }
            await openNewlyPersistedChat(avatar, created.fileName, `Created chat "${created.fileName}"`);
        }),
        refreshActiveChat: () => run(async () => {
            const rev = sessionRevision;
            while (activeMutationCount > 0 && sessionRevision === rev) await mutationQueue.catch(() => {});
            if (sessionRevision === rev && state.selectedCharacterAvatar && state.selectedChatFile) await hydrateChat(state.selectedCharacterAvatar, state.selectedChatFile, rev);
        }),
        sendMessage: (text, options) => genCtrl.sendMessage(text, options),
        retryLastMessage: () => genCtrl.retryLastMessage(),
        stopGeneration: () => genCtrl.stopGeneration(),
        switchSwipe: (messageId, deltaOrIndex) => run(() => {
            assertAuthoritativeIndex('switch swipe');
            const capturedRev = sessionRevision; const target = state.messages.find((m) => m.messageId === messageId);
            if (!target || target.swipes.length === 0) return Promise.reject(new Error(`Message #${messageId} not found`));
            return runSerializedChatMutation('switch swipe', async () => {
                assertAuthoritativeIndex('switch swipe');
                const msg = state.messages.find((m) => m.messageId === messageId);
                if (!msg || msg.id !== target.id || msg.swipes.length === 0) throw new Error(`Message #${messageId} changed before swipe switch.`);
                const nextSwipeId = resolveSwipeIndex(msg, deltaOrIndex); const nextContent = msg.swipes[nextSwipeId] ?? msg.content;
                const ctx = buildChatContext();
                await client.saveChatMessage(ctx, messageId, nextContent, msg.swipes, nextSwipeId);
                if (sessionRevision !== capturedRev) return;
                const nextStateId = Array.isArray(msg.swipeStateIds) && nextSwipeId < msg.swipeStateIds.length ? (msg.swipeStateIds[nextSwipeId] ?? null) : (msg.stateId ?? null);
                const hasReasoning = Array.isArray(msg.swipeReasonings) && nextSwipeId < msg.swipeReasonings.length;
                const nextReasoning = hasReasoning ? (msg.swipeReasonings?.[nextSwipeId] ?? null) : undefined;
                const [varsRes, branchStates] = await Promise.all([
                    client.getVariables(ctx, { scope: 'chat' }).catch(() => null),
                    (state.selectedCharacterAvatar && state.selectedChatFile && state.stableChatId)
                        ? client.listBranchStates(state.selectedCharacterAvatar, state.selectedChatFile, state.stableChatId, state.workspaceKey).catch(() => state.branchStates)
                        : Promise.resolve(state.branchStates),
                ]);
                if (sessionRevision !== capturedRev) return;
                const updatedMessages = state.messages.map((m): NativeChatMessage => {
                    if (m.messageId !== messageId) return m;
                    const { reasoning: prevReasoning, ...rest } = m;
                    const resolved = hasReasoning ? nextReasoning : (prevReasoning ?? null);
                    return { ...rest, swipeId: nextSwipeId, content: nextContent, stateId: nextStateId, hasSandboxHtml: detectSandboxHtml(nextContent), ...(resolved ? { reasoning: resolved } : {}) };
                });
                const chatKey = buildScopeBucketKey({ scope: 'chat' }, ctx);
                patch({
                    messages: updatedMessages, branchStates, activeStateId: varsRes?.stateId ?? nextStateId ?? state.activeStateId,
                    ...(varsRes ? { chatVariables: varsRes.variables, scopedVariables: { ...state.scopedVariables, [chatKey]: toScopedBucket(varsRes) } } : {}),
                });
            }, { structural: false });
        }),
        editMessage: (messageId, content) => run(() => {
            assertAuthoritativeIndex('edit message');
            const capturedRev = sessionRevision; const target = state.messages.find((m) => m.messageId === messageId);
            if (!target) return Promise.reject(new Error(`Message #${messageId} not found`));
            return runSerializedChatMutation('edit message', async () => {
                assertAuthoritativeIndex('edit message');
                const msg = state.messages.find((m) => m.messageId === messageId);
                if (!msg || msg.id !== target.id) throw new Error(`Message #${messageId} changed before edit could execute.`);
                const nextSwipes = msg.swipes.slice(); nextSwipes[msg.swipeId] = content;
                await client.saveChatMessage(buildChatContext(), messageId, content, nextSwipes, msg.swipeId);
                if (sessionRevision === capturedRev) patch({ messages: state.messages.map((m) => (m.messageId === messageId ? { ...m, content, swipes: nextSwipes, hasSandboxHtml: detectSandboxHtml(content) } : m)) });
            }, { structural: false });
        }),
        deleteMessage: (messageId) => deleteFloorsLocked('delete message', [messageId], () => client.deleteChatMessage(buildChatContext(), messageId)),
        deleteMessages: (messageIds) => {
            const uniqueIds = Array.from(new Set(messageIds.filter((id) => Number.isSafeInteger(id) && id >= 0)));
            return uniqueIds.length === 0 ? Promise.resolve({ deleted: 0 }) : deleteFloorsLocked('delete messages', uniqueIds, () => client.deleteChatMessages(buildChatContext(), uniqueIds));
        },
        forkBranchFromMessage: (messageId) => run(() => {
            const capturedRev = sessionRevision; const target = state.messages.find((m) => m.messageId === messageId);
            return runSerializedChatMutation('fork branch', async () => {
                assertAuthoritativeIndex('fork branch');
                const avatar = state.selectedCharacterAvatar; const sourceFileName = state.selectedChatFile;
                const current = state.messages.find((m) => m.messageId === messageId);
                if (!avatar || !sourceFileName || !target || !current || current.id !== target.id) throw new Error(`Active chat and floor #${messageId} are required to fork`);
                const base = sourceFileName.replace(/\.jsonl$/iu, '').replace(/[^a-zA-Z0-9._@\u4e00-\u9fff-]/gu, '_');
                const forked = await client.forkChatBranch({ characterAvatar: avatar, sourceFileName, targetFileName: `${base}-branch-${Date.now()}.jsonl`, upToMessageIndex: messageId });
                if (sessionRevision !== capturedRev) { await refreshChatsInBackground(avatar, `Forked branch "${forked.fileName}" in background`); return; }
                await openNewlyPersistedChat(avatar, forked.fileName, `Forked branch "${forked.fileName}" from floor #${messageId}`);
            }, { structural: true });
        }),
        loadWorldBooks: () => run(async () => {
            const wbRev = ++worldBookRevision; const worldBooks = await client.listWorldBooks();
            if (worldBookRevision !== wbRev) return;
            const selected = state.selectedWorldBook && worldBooks.some((b) => b.name === state.selectedWorldBook) ? state.selectedWorldBook : (worldBooks[0]?.name ?? null);
            if (!selected) { patch({ worldBooks, selectedWorldBook: null, worldEntries: [], worldSearchHits: [], worldBookError: null }); return; }
            await fetchBookEntries(selected, wbRev, { worldBooks }, false);
        }),
        selectWorldBook: (bookName) => run(async () => { const wbRev = ++worldBookRevision; worldSearchReqSeq += 1; patch({ selectedWorldBook: bookName, worldEntries: [], worldSearchHits: [], worldBookError: null }); await fetchBookEntries(bookName, wbRev, {}, true); }),
        upsertWorldEntry: (bookName, entry) => run(async () => { const saved = await client.upsertWorldEntry(bookName, entry); await refreshWorldBookAfterMutation(bookName, `Saved WorldInfo entry #${saved.uid}`); return saved; }),
        deleteWorldEntry: (bookName, uid) => run(async () => { await client.deleteWorldEntry(bookName, uid); await refreshWorldBookAfterMutation(bookName, `Deleted WorldInfo entry #${uid}`); }),
        searchWorldInfo: (query, modes) => run(async () => {
            const capturedBook = state.selectedWorldBook; const capturedWbRev = worldBookRevision; const reqSeq = ++worldSearchReqSeq;
            const hits = await client.searchWorldInfo(query, { ...(capturedBook ? { books: [capturedBook] } : {}), ...(modes?.length ? { modes } : {}) });
            if (worldSearchReqSeq === reqSeq && state.selectedWorldBook === capturedBook && worldBookRevision === capturedWbRev) patch({ worldSearchQuery: query, worldSearchHits: hits });
            return hits;
        }),
        syncWorldBookGraph: (bookName) => run(async () => patch({ statusMessage: (await client.syncWorldBookGraph(bookName)).summary })),
        syncWorldBookVectors: (bookName) => run(async () => patch({ statusMessage: (await client.syncWorldBookVectors(bookName)).summary })),
        loadPresets: () => run(async () => patch({ presets: await client.listPresets() })),
        selectPreset: (presetType, name) => { ejsReqSeq += 1; ctxPreviewReqSeq += 1; patch({ selectedPresetType: presetType, selectedPresetName: name, ejsPreview: null, contextPreview: null }); void store.loadScripts(); },
        savePreset: (presetType, name, rawJson) => run(async () => {
            await client.savePreset(presetType, name, rawJson);
            patch({ presets: await client.listPresets(), selectedPresetType: presetType, selectedPresetName: name, statusMessage: `Saved preset ${name}` });
        }),
        previewEjsTemplate: (source) => run(async () => {
            const rev = sessionRevision; const seq = ++ejsReqSeq;
            const capturedPresetType = state.selectedPresetType; const capturedPresetName = state.selectedPresetName;
            const charObj = state.characters.find((c) => c.avatar === state.selectedCharacterAvatar);
            const res = await client.previewEjsTemplate({
                source, ...(charObj?.name ? { characterName: charObj.name } : {}), ...(state.selectedChatFile ? { chatFile: state.selectedChatFile } : {}),
                ...(state.stableChatId ? { stableChatId: state.stableChatId } : {}), ...(capturedPresetName ? { presetName: capturedPresetName } : {}), activeWorldBooks: activeWorldBooksForChar(),
            });
            if (sessionRevision === rev && ejsReqSeq === seq && state.selectedPresetType === capturedPresetType && state.selectedPresetName === capturedPresetName) patch({ ejsPreview: res });
            return res;
        }),
        compileContextPreview: () => run(async () => {
            const rev = sessionRevision; const seq = ++ctxPreviewReqSeq;
            const capturedPresetType = state.selectedPresetType; const capturedPresetName = state.selectedPresetName;
            const avatar = state.selectedCharacterAvatar ?? state.characters[0]?.avatar ?? '';
            const charObj = state.characters.find((c) => c.avatar === avatar);
            const modelId = state.selectedModelId.trim();
            const res = await client.compileContextPreview({
                characterAvatar: avatar, characterName: charObj?.name ?? 'Character', fileName: state.selectedChatFile ?? '', stableChatId: state.stableChatId ?? '',
                ...(capturedPresetName ? { presetName: capturedPresetName } : {}), ...(state.selectedConnectionId ? { connectionRef: state.selectedConnectionId } : {}),
                ...(modelId ? { modelId } : {}), activeWorldBooks: activeWorldBooksForChar(),
            });
            if (sessionRevision === rev && ctxPreviewReqSeq === seq && state.selectedPresetType === capturedPresetType && state.selectedPresetName === capturedPresetName) patch({ contextPreview: res });
            return res;
        }),
        loadScripts: async () => { const rev = sessionRevision; const seq = ++scriptsReqSeq; const next = await client.listScripts(buildChatContext()).catch(() => null); if (next && sessionRevision === rev && scriptsReqSeq === seq) updateScripts(next); },
        approveScript: (target) => mutateScript(`Approved script ${target.id}`, () => client.approveScript(target)),
        revokeScriptApproval: (target) => mutateScript(`Revoked approval for ${target.id}`, () => client.revokeScriptApproval(target)),
        toggleScriptEnabled: (target, enabled) => mutateScript(`${enabled ? 'Enabled' : 'Disabled'} script ${target.id}`, () => client.toggleScriptEnabled(target, enabled)),
        triggerScriptButton: (target, buttonName) => run(async () => {
            const found = state.scripts.find((s) => s.scopeKind === target.scope && s.ownerId === target.ownerId && s.id === target.id);
            if (!found || !isScriptExecutable(found)) throw new Error(`Script "${target.id}" is not approved and enabled for execution.`);
            const ctx = buildChatContext(); const res = await client.triggerScriptButton(ctx, target, buttonName);
            const chatKey = buildScopeBucketKey({ scope: 'chat' }, ctx);
            patch({
                statusMessage: res.summary,
                ...(res.variables ? { chatVariables: res.variables, scopedVariables: { ...state.scopedVariables, [chatKey]: { scope: 'chat', scopeKey: chatKey, revision: Date.now(), variables: res.variables, stateId: state.activeStateId, error: null, loaded: true } } } : {}),
            });
        }),
        syncRuntimeSnapshotFromHost: (snapshot) => { violations = snapshot.violations.slice(); patch({ scriptRuntimeSnapshot: { ...snapshot, violations: snapshot.violations.slice() } }); },
        loadScopeVariables: (option) => run(async () => {
            const normalized = normalizeScopeOption(option.scope, option);
            const rev = sessionRevision; const ctx = buildChatContext(); const bucketKey = buildScopeBucketKey(normalized, ctx);
            try {
                const snap = await client.getVariables(ctx, normalized);
                if (normalized.scope === 'global' || sessionRevision === rev) applyVariableSnapshot(normalized, ctx, snap);
                return snap;
            } catch (err) {
                if (normalized.scope === 'global' || sessionRevision === rev) patch({ scopedVariables: { ...state.scopedVariables, [bucketKey]: { scope: normalized.scope, scopeKey: bucketKey, revision: 0, variables: {}, stateId: null, error: toErrorMessage(err), loaded: false } } });
                throw err;
            }
        }),
        setVariable: (scope, key, value, option) => mutateVariable(scope, option, (ctx) => client.setVariable(ctx, scope, key, value, option)),
        deleteVariable: (scope, key, option) => mutateVariable(scope, option, (ctx) => client.deleteVariable(ctx, scope, key, option)),
        applySlashMutations: (result) => run(async () => {
            if (result.mutatedChat) await store.refreshActiveChat();
            if (result.mutatedVariables) {
                const rev = sessionRevision; const ctx = buildChatContext();
                const [chatSnap, globalVars] = await Promise.all([state.selectedChatFile ? client.getVariables(ctx, { scope: 'chat' }).catch(() => null) : Promise.resolve(null), client.getGlobalVariables().catch(() => null)]);
                if (globalVars) patch({ globalVariables: globalVars });
                if (chatSnap && sessionRevision === rev) applyVariableSnapshot({ scope: 'chat' }, ctx, chatSnap);
            }
            if (result.mutatedWorldInfo) await store.loadWorldBooks();
            if (result.triggerRequested && !state.isGenerating && state.selectedChatFile) {
                const last = state.messages[state.messages.length - 1];
                if (last?.role === 'user') await store.retryLastMessage();
                else if (last?.role === 'assistant') await store.sendMessage('', { mode: 'continue' });
            }
        }),
        async refreshAgentAndMcp() {
            const [agentProfiles, agentRuns, agentSessions, mcpServers, llmConnections, syncStatus] = await Promise.all([
                client.listAgentProfiles().catch(() => state.agentProfiles), client.listAgentRuns().catch(() => state.agentRuns),
                client.listAgentSessions().catch(() => state.agentSessions), client.listMcpServers().catch(() => state.mcpServers),
                client.listLlmConnections().catch(() => state.llmConnections), client.getSyncStatus().catch(() => state.syncStatus),
            ]);
            patch({ agentProfiles, agentRuns, agentSessions, mcpServers, llmConnections, syncStatus });
        },
        createAgentSession: () => run(async () => {
            const session = await client.createAgentSession();
            const agentSessions = await client.listAgentSessions().catch(() => [session, ...state.agentSessions]);
            patch({ agentSessions, selectedAgentSessionId: session.sessionId, statusMessage: `Created agent session "${session.title || session.sessionId}"` });
            return session;
        }),
        selectAgentSession: (sessionId) => patch({ selectedAgentSessionId: sessionId }),
        startAgentSessionRun: (sessionId, prompt) => run(async () => {
            const trimmed = prompt.trim();
            if (!sessionId.trim() || !trimmed) throw new Error('Agent session ID and non-empty prompt are required.');
            const started = await client.startAgentSessionRun(sessionId, trimmed);
            const [agentRuns, agentSessions] = await Promise.all([client.listAgentRuns().catch(() => [started, ...state.agentRuns]), client.listAgentSessions().catch(() => state.agentSessions)]);
            patch({ agentRuns, agentSessions, selectedAgentSessionId: sessionId, statusMessage: `Started agent run ${started.runId}` });
            return started;
        }),
        toggleMcpServer: (id, enabled) => run(async () => { const updated = await client.toggleMcpServer(id, enabled); patch({ mcpServers: state.mcpServers.map((s) => (s.id === id ? updated : s)) }); }),
        updateSettings: (settingsPatch) => run(async () => patch({ settings: await client.updateSettings(settingsPatch), statusMessage: 'Settings saved' })),
        appendCommandAudit: (entry) => patch({ commandAuditLog: [...state.commandAuditLog.slice(-99), entry] }),
        dismissScriptViolations: () => { violations = []; patch({ scriptRuntimeSnapshot: { ...state.scriptRuntimeSnapshot, violations: [] } }); },
        clearError: () => patch({ error: null }),
    };

    return store;
}
