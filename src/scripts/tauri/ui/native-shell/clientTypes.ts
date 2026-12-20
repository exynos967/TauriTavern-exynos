import type {
    NativeAgentProfileSummary, NativeAgentRunSummary, NativeAgentSessionSummary,
    NativeBranchStateNode, NativeCharacterSummary, NativeChatMessage, NativeChatPayload,
    NativeChatSummary, NativeCommitGenerationMessageInput, NativeCommitGenerationMessageResult,
    NativeCreateChatResult, NativeEjsPreviewResult, NativeForkBranchResult,
    NativeGenerationResult, NativeGenerationStreamHandlers, NativeLlmConnectionSummary,
    NativeMcpServerSummary, NativePresetSummary, NativeRuntimeHostStatus,
    NativeScriptApproveTarget, NativeScriptItem, NativeScriptTarget, NativeSendMessageOptions,
    NativeSettingsSnapshot, NativeShellMode, NativeShellState, NativeSwipeTarget, NativeSyncStatus,
    NativeVariableSnapshot, NativeVariableTargetOption, NativeWorldBookSummary, NativeWorldEntry,
    NativeWorldEntryUpsertInput, NativeWorldSearchHit, NativeWorldSearchMode, RightInspectorTab,
    ShellTheme, NativeShellView, NativeShellCommandAuditEntry,
} from './types.ts';

export type NativeStreamCompletionInput = {
    context: TauriTavernHelperChatContext;
    messages: NativeChatMessage[];
    userPrompt: string;
    presetName?: string;
    connectionRef?: string;
    modelId?: string;
    mode?: 'chat' | 'continue' | 'regenerate' | 'impersonate';
    upToMessageCount?: number;
    impersonatePrompt?: string;
    worldBooks?: string[];
};

export type NativeShellClient = {
    readonly mode: NativeShellMode;
    waitForReady(): Promise<void>;
    listCharacters(): Promise<NativeCharacterSummary[]>;
    listCharacterChats(characterAvatar: string): Promise<NativeChatSummary[]>;
    loadChatMessages(characterAvatar: string, fileName: string, maxLines?: number): Promise<NativeChatPayload>;
    createCharacterChat(input: { characterAvatar: string; characterName: string; fileName: string; firstMes?: string }): Promise<NativeCreateChatResult>;
    forkChatBranch(input: { characterAvatar: string; sourceFileName: string; targetFileName: string; upToMessageIndex: number }): Promise<NativeForkBranchResult>;
    saveChatMessage(context: TauriTavernHelperChatContext, messageId: number, content: string, swipes?: string[], swipeId?: number, extra?: Record<string, unknown>): Promise<void>;
    createChatMessage(context: TauriTavernHelperChatContext, message: { role: NativeChatMessage['role']; name: string; content: string; sendDate: string; extra?: Record<string, unknown> }): Promise<void>;
    deleteChatMessage(context: TauriTavernHelperChatContext, messageId: number): Promise<void>;
    deleteChatMessages(context: TauriTavernHelperChatContext, ids: number[]): Promise<{ deleted: number }>;
    getChatMessagesRaw(context: TauriTavernHelperChatContext, range: string, options?: Record<string, unknown>): Promise<Record<string, unknown>[]>;
    setChatMessagesRaw(context: TauriTavernHelperChatContext, patches: Record<string, unknown>[]): Promise<Record<string, unknown>[]>;
    createChatMessagesRaw(context: TauriTavernHelperChatContext, messages: Record<string, unknown>[]): Promise<Record<string, unknown>[]>;
    getLastMessageId(context: TauriTavernHelperChatContext): Promise<number>;
    getTavernRegexes(context: TauriTavernHelperChatContext, query?: Record<string, unknown>): Promise<Record<string, unknown>[]>;
    replaceTavernRegexes(context: TauriTavernHelperChatContext, scope: string, regexes: Record<string, unknown>[]): Promise<Record<string, unknown>[]>;
    formatAsTavernRegexedString(context: TauriTavernHelperChatContext, req: Record<string, unknown>): Promise<string>;
    streamChatCompletion(input: NativeStreamCompletionInput, handlers: NativeGenerationStreamHandlers): Promise<NativeGenerationResult>;
    commitGenerationMessage(input: NativeCommitGenerationMessageInput): Promise<NativeCommitGenerationMessageResult>;
    discardPendingGenerationStream(streamId: string): Promise<void>;
    bridgeGenerate(context: TauriTavernHelperChatContext, config?: Record<string, unknown>, onStreamToken?: (chunk: { generationId: string; token: string; fullText: string }) => void): Promise<{ generationId: string; text: string }>;
    bridgeGenerateRaw(context: TauriTavernHelperChatContext, config?: Record<string, unknown>, onStreamToken?: (chunk: { generationId: string; token: string; fullText: string }) => void): Promise<{ generationId: string; text: string }>;
    cancelGeneration(generationId: string): Promise<{ stopped: boolean }>;
    stopGenerationById(generationId: string): Promise<{ stoppedIds: string[] }>;
    stopAllGeneration(): Promise<{ stoppedIds: string[] }>;
    listBranchStates(characterAvatar: string, fileName: string, stableChatId: string, workspaceKey?: string | null): Promise<NativeBranchStateNode[]>;
    commitBranchState(input: { characterAvatar: string; fileName: string; stableChatId: string; workspaceKey?: string | null; parentStateId: string | null; variables: Record<string, unknown>; sceneWorkingSet?: Record<string, unknown> }): Promise<NativeBranchStateNode>;
    getVariables(context: TauriTavernHelperChatContext, option?: NativeVariableTargetOption): Promise<NativeVariableSnapshot>;
    replaceVariables(context: TauriTavernHelperChatContext, variables: Record<string, unknown>, option?: NativeVariableTargetOption): Promise<NativeVariableSnapshot>;
    insertOrAssignVariables(context: TauriTavernHelperChatContext, variables: Record<string, unknown>, option?: NativeVariableTargetOption): Promise<NativeVariableSnapshot>;
    deleteVariableAtomic(context: TauriTavernHelperChatContext, path: string, option?: NativeVariableTargetOption): Promise<NativeVariableSnapshot>;
    setVariable(context: TauriTavernHelperChatContext, scope: TauriTavernHelperVariableScope, key: string, value: unknown, option?: Partial<NativeVariableTargetOption>): Promise<NativeVariableSnapshot>;
    deleteVariable(context: TauriTavernHelperChatContext, scope: TauriTavernHelperVariableScope, key: string, option?: Partial<NativeVariableTargetOption>): Promise<NativeVariableSnapshot>;
    getGlobalVariables(): Promise<Record<string, unknown>>;
    setGlobalVariables(variables: Record<string, unknown>): Promise<Record<string, unknown>>;
    listWorldBooks(): Promise<NativeWorldBookSummary[]>;
    listWorldEntries(bookName: string): Promise<NativeWorldEntry[]>;
    upsertWorldEntry(bookName: string, entry: NativeWorldEntryUpsertInput): Promise<NativeWorldEntry>;
    setLorebookEntriesRaw(bookName: string, entries: Record<string, unknown>[]): Promise<Record<string, unknown>[]>;
    createLorebookEntriesRaw(bookName: string, entries: Record<string, unknown>[]): Promise<Record<string, unknown>[]>;
    deleteWorldEntry(bookName: string, uid: number): Promise<void>;
    deleteLorebookEntriesRaw(bookName: string, uids: number[]): Promise<{ deleted: number }>;
    searchWorldInfo(query: string, options?: { books?: string[]; modes?: NativeWorldSearchMode[]; topK?: number }): Promise<NativeWorldSearchHit[]>;
    syncWorldBookGraph(bookName: string): Promise<{ synced: boolean; summary: string }>;
    syncWorldBookVectors(bookName: string): Promise<{ synced: boolean; summary: string }>;
    listPresets(): Promise<NativePresetSummary[]>;
    savePreset(presetType: string, name: string, rawJson: string): Promise<NativePresetSummary>;
    deletePreset(presetType: string, name: string): Promise<void>;
    previewEjsTemplate(input: { source: string; characterName?: string; chatFile?: string; stableChatId?: string; presetName?: string; activeWorldBooks?: string[] }): Promise<NativeEjsPreviewResult>;
    compileContextPreview(input: { characterAvatar: string; characterName: string; fileName: string; stableChatId: string; presetName?: string; connectionRef?: string; modelId?: string; activeWorldBooks?: string[] }): Promise<NativeEjsPreviewResult>;
    listScripts(context: TauriTavernHelperChatContext): Promise<NativeScriptItem[]>;
    approveScript(target: NativeScriptApproveTarget): Promise<NativeScriptItem>;
    revokeScriptApproval(target: NativeScriptTarget): Promise<NativeScriptItem>;
    toggleScriptEnabled(target: NativeScriptTarget, enabled: boolean): Promise<NativeScriptItem>;
    triggerScriptButton(context: TauriTavernHelperChatContext, target: NativeScriptTarget, buttonName: string): Promise<{ summary: string; variables?: Record<string, unknown> }>;
    attachScopedScriptRuntime?(runtime: TauriTavernScopedScriptRuntime | null): void;
    listAgentProfiles(): Promise<NativeAgentProfileSummary[]>;
    listAgentRuns(): Promise<NativeAgentRunSummary[]>;
    listAgentSessions(): Promise<NativeAgentSessionSummary[]>;
    createAgentSession(): Promise<NativeAgentSessionSummary>;
    startAgentSessionRun(sessionId: string, prompt: string): Promise<NativeAgentRunSummary>;
    listMcpServers(): Promise<NativeMcpServerSummary[]>;
    toggleMcpServer(id: string, enabled: boolean): Promise<NativeMcpServerSummary>;
    listLlmConnections(): Promise<NativeLlmConnectionSummary[]>;
    getSyncStatus(): Promise<NativeSyncStatus>;
    getSettings(): Promise<NativeSettingsSnapshot>;
    updateSettings(patch: Partial<NativeSettingsSnapshot>): Promise<NativeSettingsSnapshot>;
    triggerSlash(context: TauriTavernHelperChatContext, command: string): Promise<TauriTavernSlashExecuteResult & { chatVariables?: Record<string, unknown>; globalVariables?: Record<string, unknown> }>;
    substituteParams(context: TauriTavernHelperChatContext, text: string): Promise<string>;
};

export type NativeShellStore = {
    readonly client: NativeShellClient;
    getSnapshot(): NativeShellState;
    subscribe(listener: () => void): () => void;
    bootstrap(): Promise<void>;
    setView(view: NativeShellView): void;
    setRightTab(tab: RightInspectorTab): void;
    toggleLeftDrawer(): void;
    toggleRightDrawer(): void;
    setTheme(theme: ShellTheme): void;
    selectConnection(connectionId: string | null): void;
    selectModelId(modelId: string): void;
    runSerializedChatMutation<T>(action: string, fn: () => Promise<T>, options?: { structural?: boolean }): Promise<T>;
    setRuntimeHostStatus(status: NativeRuntimeHostStatus): void;
    reportRuntimeWarning(warning: string): void;
    selectCharacter(avatar: string): Promise<void>;
    selectChat(fileName: string): Promise<void>;
    createNewChat(fileName?: string): Promise<void>;
    refreshActiveChat(): Promise<void>;
    sendMessage(text: string, options?: NativeSendMessageOptions): Promise<void>;
    retryLastMessage(): Promise<void>;
    stopGeneration(): Promise<void>;
    switchSwipe(messageId: number, deltaOrIndex: NativeSwipeTarget): Promise<void>;
    editMessage(messageId: number, content: string): Promise<void>;
    deleteMessage(messageId: number): Promise<void>;
    deleteMessages(messageIds: number[]): Promise<{ deleted: number }>;
    forkBranchFromMessage(messageId: number): Promise<void>;
    loadWorldBooks(): Promise<void>;
    selectWorldBook(bookName: string): Promise<void>;
    upsertWorldEntry(bookName: string, entry: NativeWorldEntryUpsertInput): Promise<NativeWorldEntry>;
    deleteWorldEntry(bookName: string, uid: number): Promise<void>;
    searchWorldInfo(query: string, modes?: NativeWorldSearchMode[]): Promise<NativeWorldSearchHit[]>;
    syncWorldBookGraph(bookName: string): Promise<void>;
    syncWorldBookVectors(bookName: string): Promise<void>;
    loadPresets(): Promise<void>;
    selectPreset(presetType: string, name: string): void;
    savePreset(presetType: string, name: string, rawJson: string): Promise<void>;
    previewEjsTemplate(source: string): Promise<NativeEjsPreviewResult>;
    compileContextPreview(): Promise<NativeEjsPreviewResult>;
    loadScripts(): Promise<void>;
    approveScript(target: NativeScriptApproveTarget): Promise<void>;
    revokeScriptApproval(target: NativeScriptTarget): Promise<void>;
    toggleScriptEnabled(target: NativeScriptTarget, enabled: boolean): Promise<void>;
    triggerScriptButton(target: NativeScriptTarget, buttonName: string): Promise<void>;
    syncRuntimeSnapshotFromHost(snapshot: import('../../../../tauri/main/services/tavern-helper/scoped-script-runtime.js').ScopedScriptRuntimeSnapshot): void;
    loadScopeVariables(option: NativeVariableTargetOption): Promise<NativeVariableSnapshot>;
    setVariable(scope: TauriTavernHelperVariableScope, key: string, value: unknown, option?: Partial<NativeVariableTargetOption>): Promise<void>;
    deleteVariable(scope: TauriTavernHelperVariableScope, key: string, option?: Partial<NativeVariableTargetOption>): Promise<void>;
    applySlashMutations(result: { mutatedChat?: boolean; mutatedVariables?: boolean; mutatedWorldInfo?: boolean; triggerRequested?: boolean }): Promise<void>;
    refreshAgentAndMcp(): Promise<void>;
    createAgentSession(): Promise<NativeAgentSessionSummary>;
    selectAgentSession(sessionId: string | null): void;
    startAgentSessionRun(sessionId: string, prompt: string): Promise<NativeAgentRunSummary>;
    toggleMcpServer(id: string, enabled: boolean): Promise<void>;
    updateSettings(patch: Partial<NativeSettingsSnapshot>): Promise<void>;
    appendCommandAudit(entry: NativeShellCommandAuditEntry): void;
    dismissScriptViolations(): void;
    clearError(): void;
};
