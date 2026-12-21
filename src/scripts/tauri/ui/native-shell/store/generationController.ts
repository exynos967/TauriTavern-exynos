import type {
    NativeChatMessage, NativeCommitGenerationMessageResult, NativeGenerationResult,
    NativeSendMessageOptions, NativeShellClient, NativeShellState,
} from '../types.ts';

export type GenerationControllerDeps = {
    client: NativeShellClient;
    getState: () => NativeShellState;
    patch: (partial: Partial<NativeShellState>) => void;
    getSessionRevision: () => number;
    buildChatContext: () => TauriTavernHelperChatContext;
    activeWorldBooksForChar: () => string[];
    hydrateChat: (avatar: string, fileName: string, expectedRev: number) => Promise<void>;
    detectSandboxHtml: (content: string) => boolean;
    toErrorMessage: (error: unknown) => string;
};

export type GenerationController = {
    sendMessage(text: string, options?: NativeSendMessageOptions): Promise<void>;
    retryLastMessage(): Promise<void>;
    stopGeneration(): Promise<void>;
    invalidateActiveSession(): void;
};

type RetryConfig = { presetName?: string; connectionRef?: string; modelId?: string };
const formatNow = (): string => new Date().toISOString().slice(0, 16).replace('T', ' ');

export function createGenerationController(deps: GenerationControllerDeps): GenerationController {
    let locked = false;
    let runSeq = 0;
    let activeRunId: string | null = null;
    let activeGenId: string | null = null;
    let activeRollback: (() => void) | null = null;
    let lastRetryConfig: RetryConfig | null = null;
    const cancelledRuns = new Set<string>();
    const cancelledGenerations = new Set<string>();

    const normalize = (raw: NativeChatMessage[]): NativeChatMessage[] => raw.map((m) => ({ ...m, hasSandboxHtml: m.hasSandboxHtml ?? deps.detectSandboxHtml(m.content) }));
    const failSync = (msg: string): Promise<never> => { deps.patch({ error: msg }); return Promise.reject(new Error(msg)); };
    const clearGen = (extra: Partial<NativeShellState> = {}) => deps.patch({ isGenerating: false, activeGenerationId: null, streamingMessageId: null, ...extra });

    const discardPendingStream = (streamId: string | undefined) => {
        if (!streamId) return;
        void deps.client.discardPendingGenerationStream(streamId).catch(() => {});
    };

    const applyPostStreamExtras = (res: NativeGenerationResult, commitRes?: NativeCommitGenerationMessageResult) => {
        const extraPatch: Partial<NativeShellState> = { canRetryLastMessage: false, needsChatReload: false };
        const globalVariables = commitRes?.nextGlobalVariables ?? res.globalVariables;
        if (globalVariables) extraPatch.globalVariables = globalVariables;
        if (res.compiledPieces) {
            extraPatch.contextPreview = {
                renderedText: '', diagnostics: [], mutations: [], compiledPieces: res.compiledPieces,
                ...(typeof res.totalTokens === 'number' ? { totalTokens: res.totalTokens } : {}),
            };
        }
        clearGen(extraPatch);
    };

    const runGeneration = (mode: 'chat' | 'continue' | 'regenerate', userText: string, options: NativeSendMessageOptions, isRetry: boolean): Promise<void> => {
        const trimmed = userText.trim();
        if (!isRetry && mode === 'chat' && !trimmed) return Promise.resolve();

        const initialState = deps.getState();
        if (locked || initialState.isGenerating) return failSync('A generation is already in progress. Stop it before starting another.');
        if (initialState.isMutatingMessages) return failSync('A chat mutation is in progress. Wait for it to finish before generating.');
        const characterAvatar = initialState.selectedCharacterAvatar;
        const chatFile = initialState.selectedChatFile;
        if (!characterAvatar || !chatFile) return failSync('Select or create a chat before generating a response.');

        let targetAssistant: NativeChatMessage | null = null;
        if (mode === 'continue' || mode === 'regenerate') {
            if (!initialState.indexAuthoritative || initialState.needsChatReload) return failSync(`Cannot ${mode}: chat requires reload before modifying floors.`);
            const tail = initialState.messages[initialState.messages.length - 1];
            if (!tail || tail.role !== 'assistant') {
                return failSync(`Cannot ${mode}: the latest floor must be an assistant message.`);
            }
            targetAssistant = tail;
        } else if (isRetry) {
            if (initialState.needsChatReload || !initialState.indexAuthoritative) {
                return failSync('Cannot retry: chat state may have partially committed. Reload Chat first.');
            }
            const tail = initialState.messages[initialState.messages.length - 1];
            if (tail?.role !== 'user') {
                return failSync('Cannot retry: the latest floor is not a user message. Use Regenerate or Reload Chat instead.');
            }
        }

        locked = true;
        const runId = `gen_run_${++runSeq}`;
        activeRunId = runId; activeGenId = null;
        const capturedRev = deps.getSessionRevision();
        let expectedStableChatId = initialState.stableChatId;
        const charName = initialState.characters.find((c) => c.avatar === characterAvatar)?.name ?? 'Assistant';
        const presetName = options.presetName ?? (isRetry ? lastRetryConfig?.presetName : undefined) ?? initialState.selectedPresetName ?? undefined;
        const connectionRef = options.connectionRef ?? (isRetry ? lastRetryConfig?.connectionRef : undefined) ?? initialState.selectedConnectionId ?? undefined;
        const modelId = (options.modelId ?? (isRetry ? lastRetryConfig?.modelId : undefined) ?? initialState.selectedModelId ?? '').trim() || undefined;
        lastRetryConfig = {
            ...(presetName ? { presetName } : {}),
            ...(connectionRef ? { connectionRef } : {}),
            ...(modelId ? { modelId } : {}),
        };

        let boundGenId: string | null = null;
        let streamGenId: string | null = null;
        let rolledBack = false;
        let committedAssistant = false;
        let rollback: () => void = () => {};
        let canRetryOnError = isRetry;

        const isSameSession = (): boolean => {
            const st = deps.getState();
            return deps.getSessionRevision() === capturedRev && st.selectedCharacterAvatar === characterAvatar
                && st.selectedChatFile === chatFile && st.stableChatId === expectedStableChatId;
        };
        const isCancelled = (): boolean => cancelledRuns.has(runId) || (boundGenId !== null && cancelledGenerations.has(boundGenId));

        return (async () => {
            try {
                let committedMessages = initialState.messages.slice();
                let placeholderId = '';
                let originalFloor: NativeChatMessage | null = null;

                if (mode === 'chat' && !isRetry) {
                    const ctxBefore = deps.buildChatContext();
                    await deps.client.createChatMessage(ctxBefore, { role: 'user', name: ctxBefore.userName ?? '调查员', content: trimmed, sendDate: formatNow() });
                    if (!isSameSession()) return;
                    const reloaded = await deps.client.loadChatMessages(characterAvatar, chatFile);
                    if (!isSameSession()) return;
                    committedMessages = normalize(reloaded.messages);
                    expectedStableChatId = reloaded.stableChatId;
                    canRetryOnError = true;
                    deps.patch({
                        stableChatId: reloaded.stableChatId, workspaceKey: reloaded.workspaceKey, totalMessages: reloaded.totalMessages,
                        startIndex: reloaded.startIndex, hasMoreBefore: reloaded.hasMoreBefore, indexAuthoritative: reloaded.indexAuthoritative,
                        chatRevision: reloaded.chatRevision ?? 0, messages: committedMessages, needsChatReload: false, error: null,
                    });
                    if (isCancelled()) return;
                }

                if (mode === 'chat') {
                    placeholderId = `ast-stream-${Date.now()}-${runSeq}`;
                    const lastId = committedMessages[committedMessages.length - 1]?.messageId ?? -1;
                    const placeholder: NativeChatMessage = {
                        id: placeholderId, messageId: lastId + 1, role: 'assistant', name: charName, content: '',
                        swipes: [''], swipeId: 0, sendDate: formatNow(), stateId: deps.getState().activeStateId, hasSandboxHtml: false,
                    };
                    rollback = () => {
                        if (rolledBack || !isSameSession()) return;
                        rolledBack = true;
                        deps.patch({ messages: deps.getState().messages.filter((m) => m.id !== placeholderId) });
                    };
                    activeRollback = rollback;
                    deps.patch({ messages: [...committedMessages, placeholder], isGenerating: true, activeGenerationId: null, streamingMessageId: placeholderId, canRetryLastMessage: false, needsChatReload: false, error: null });
                } else if (targetAssistant) {
                    const snapshotFloor: NativeChatMessage = { ...targetAssistant, swipes: targetAssistant.swipes.slice() };
                    originalFloor = snapshotFloor;
                    placeholderId = snapshotFloor.id;
                    rollback = () => {
                        if (rolledBack || !isSameSession()) return;
                        rolledBack = true;
                        deps.patch({ messages: deps.getState().messages.map((m) => (m.messageId === snapshotFloor.messageId ? snapshotFloor : m)) });
                    };
                    activeRollback = rollback;
                    deps.patch({ isGenerating: true, activeGenerationId: null, streamingMessageId: snapshotFloor.id, canRetryLastMessage: false, needsChatReload: false, error: null });
                }

                const streamMessages = mode === 'regenerate' && originalFloor ? committedMessages.filter((m) => m.messageId < originalFloor.messageId) : committedMessages;
                const promptText = isRetry ? (committedMessages[committedMessages.length - 1]?.content ?? '') : trimmed;
                let streamedText = '';
                let streamedReasoning = '';

                const res = await deps.client.streamChatCompletion(
                    {
                        context: deps.buildChatContext(), messages: streamMessages, userPrompt: promptText, mode,
                        ...(mode === 'regenerate' && originalFloor ? { upToMessageCount: originalFloor.messageId } : {}),
                        ...(presetName ? { presetName } : {}), ...(connectionRef ? { connectionRef } : {}),
                        ...(modelId ? { modelId } : {}), worldBooks: deps.activeWorldBooksForChar(),
                    },
                    {
                        onStart: (generationId) => {
                            boundGenId = generationId;
                            if (!isSameSession()) {
                                cancelledGenerations.add(generationId);
                                void deps.client.cancelGeneration(generationId).catch(() => {});
                                return;
                            }
                            if (isCancelled()) {
                                cancelledGenerations.add(generationId);
                                void deps.client.cancelGeneration(generationId).catch((err: unknown) => { if (isSameSession()) deps.patch({ error: `Failed to cancel generation: ${deps.toErrorMessage(err)}` }); });
                                return;
                            }
                            activeGenId = generationId;
                            deps.patch({ activeGenerationId: generationId });
                        },
                        onReasoning: (reasoning) => {
                            if (!isSameSession() || isCancelled()) return;
                            streamedReasoning = reasoning;
                            deps.patch({ messages: deps.getState().messages.map((m) => (m.id === placeholderId ? { ...m, reasoning } : m)) });
                        },
                        onToken: (_delta, fullText) => {
                            if (!isSameSession() || isCancelled()) return;
                            streamedText = fullText;
                            const preview = mode === 'continue' && originalFloor ? originalFloor.content + fullText : fullText;
                            deps.patch({
                                messages: deps.getState().messages.map((m) => (m.id === placeholderId ? { ...m, content: preview, ...(mode === 'chat' ? { swipes: [preview] } : {}), hasSandboxHtml: deps.detectSandboxHtml(preview) } : m)),
                            });
                        },
                    },
                );
                streamGenId = res.generationId || null;

                if (!isSameSession()) {
                    discardPendingStream(res.generationId);
                    return;
                }
                if (res.status === 'cancelled' || isCancelled()) {
                    discardPendingStream(res.generationId);
                    rollback();
                    clearGen({ statusMessage: 'Generation cancelled' });
                    return;
                }
                if (res.status === 'error') {
                    discardPendingStream(res.generationId);
                    throw new Error(res.error ?? 'Generation failed');
                }

                const finalText = res.text || streamedText;
                const finalReasoning = res.reasoning || streamedReasoning || undefined;
                if (finalText.trim().length === 0) {
                    discardPendingStream(res.generationId);
                    rollback();
                    clearGen({ canRetryLastMessage: canRetryOnError, error: 'Generation returned an empty response.' });
                    return;
                }

                let commitRes: NativeCommitGenerationMessageResult;
                try {
                    commitRes = await deps.client.commitGenerationMessage({
                        characterAvatar,
                        fileName: chatFile,
                        mode,
                        ...(originalFloor ? { targetMessageId: originalFloor.messageId } : {}),
                        streamId: res.generationId,
                        name: charName,
                        content: finalText,
                        ...(finalReasoning ? { reasoning: finalReasoning } : {}),
                        stateId: res.stateId ?? null,
                        sendDate: formatNow(),
                    });
                } catch (commitErr) {
                    committedAssistant = true;
                    activeRollback = null;
                    if (isSameSession()) {
                        rollback();
                        clearGen({
                            indexAuthoritative: false,
                            canRetryLastMessage: false,
                            needsChatReload: true,
                            error: deps.toErrorMessage(commitErr),
                        });
                    }
                    throw commitErr;
                }
                committedAssistant = true;
                activeRollback = null;

                if (!isSameSession()) return;
                try {
                    await deps.hydrateChat(characterAvatar, chatFile, capturedRev);
                } catch (reloadErr) {
                    if (!isSameSession()) return;
                    clearGen({
                        indexAuthoritative: false,
                        canRetryLastMessage: false,
                        needsChatReload: true,
                        error: `Assistant reply was saved, but reloading chat failed: ${deps.toErrorMessage(reloadErr)}`,
                    });
                    throw reloadErr;
                }
                if (isSameSession()) applyPostStreamExtras(res, commitRes);
            } catch (err) {
                if (committedAssistant) throw err;
                if (!isSameSession()) return;
                rollback();
                if (isCancelled()) { clearGen({ statusMessage: 'Generation cancelled' }); return; }
                clearGen({ canRetryLastMessage: canRetryOnError, error: deps.toErrorMessage(err) });
                throw err;
            } finally {
                cancelledRuns.delete(runId);
                if (boundGenId) cancelledGenerations.delete(boundGenId);
                if (streamGenId && streamGenId !== boundGenId) cancelledGenerations.delete(streamGenId);
                if (activeRunId === runId) { locked = false; activeRunId = null; activeGenId = null; activeRollback = null; }
            }
        })();
    };

    const markActiveCancelled = () => {
        const genId = activeGenId ?? deps.getState().activeGenerationId;
        if (activeRunId) cancelledRuns.add(activeRunId);
        if (genId) cancelledGenerations.add(genId);
        return genId;
    };

    return {
        sendMessage: (text, options = {}) => runGeneration(options.mode ?? 'chat', text, options, false),
        retryLastMessage: () => runGeneration('chat', '', {}, true),
        async stopGeneration() {
            const genId = markActiveCancelled();
            activeRollback?.(); clearGen();
            if (genId) {
                try { await deps.client.cancelGeneration(genId); }
                catch (err) { deps.patch({ error: `Failed to cancel generation: ${deps.toErrorMessage(err)}` }); }
            }
        },
        invalidateActiveSession() {
            const genId = markActiveCancelled();
            if (genId) void deps.client.cancelGeneration(genId).catch(() => {});
            locked = false; activeRunId = null; activeGenId = null; activeRollback = null;
        },
    };
}
