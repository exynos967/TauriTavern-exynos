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

export type CharacterSummary = NativeCharacterSummary;
export type LlmConnectionSummary = NativeLlmConnectionSummary;
export type TavernChatContextRef = TauriTavernHelperChatContext;

export type CreateCharacterInput = {
    name: string;
    description?: string;
    firstMes?: string;
    personality?: string;
    scenario?: string;
    systemPrompt?: string;
    mesExample?: string;
    creatorNotes?: string;
    tags?: string[];
    fileName?: string;
    primaryLorebook?: string;
};

export type LlmConnectionSecretRef = {
    key: string;
    id: string;
    labelSnapshot?: string;
};

export type LlmConnectionConfig = {
    schemaVersion?: number;
    kind?: string;
    id: string;
    displayName: string;
    description?: string;
    provider: {
        chatCompletionSource: string;
        customApiFormat?: string;
    };
    endpoint?: {
        baseUrl?: string;
        sourceSpecific?: Record<string, unknown>;
    };
    auth: {
        secretRef?: LlmConnectionSecretRef;
    };
    routing?: {
        reverseProxy?: { url: string } | { preset: string };
    };
    adapterHints?: {
        promptPostProcessing?: string;
        customIncludeHeaders?: string;
        customIncludeBody?: string;
        customExcludeBody?: string;
        claudePromptCaching?: string;
        openaiResponsesMode?: string;
    };
    capabilities?: {
        streaming?: string;
        toolCalling?: string;
    };
};

export type SecretSlotSummary = {
    id: string;
    value: string;
    label: string;
    active: boolean;
};

export type RegexScriptScope = 'global' | 'preset' | 'character';

export type RegexScriptItem = {
    id: string;
    scriptName: string;
    findRegex: string;
    replaceString: string;
    trimStrings: string[];
    placement: number[];
    disabled: boolean;
    markdownOnly: boolean;
    promptOnly: boolean;
    runOnEdit: boolean;
    substituteRegex: number;
    minDepth: number | null;
    maxDepth: number | null;
    scope?: RegexScriptScope;
};

export type QuickReplyEntryItem = {
    id: number;
    label: string;
    title?: string;
    message: string;
    showLabel?: boolean;
    preventAutoExecute?: boolean;
    isHidden?: boolean;
    raw?: Record<string, unknown>;
};

export type QuickReplySetItem = {
    name: string;
    version?: number;
    disableSend?: boolean;
    placeBeforeInput?: boolean;
    injectInput?: boolean;
    color?: string;
    onlyBorderColor?: boolean;
    qrList: QuickReplyEntryItem[];
    raw?: Record<string, unknown>;
};

export type SyncActionResult = {
    status: 'completed' | 'remote_request_accepted' | 'failed';
    jobId: string;
    filesTotal: number;
    bytesTotal: number;
    filesDeleted: number;
    message: string | null;
};

export type TtSyncServerSummary = {
    serverDeviceId: string;
    serverDeviceName: string;
    baseUrl: string;
    pairedAtMs: number;
    lastSyncMs: number | null;
};

export type LanSyncDeviceSummary = {
    deviceId: string;
    deviceName: string;
    lastKnownAddress: string | null;
    pairedAtMs: number;
    lastSyncMs: number | null;
};

export type WindowSafeAreaInsets = {
    top: number;
    right: number;
    bottom: number;
    left: number;
    scale: number;
    width: number;
    height: number;
    revision: number;
};

export type NativeShellInvokeOptions = { headers?: Record<string, string> };
export type NativeShellInvokeFn = (
    command: string,
    args?: Record<string, unknown> | Uint8Array,
    options?: NativeShellInvokeOptions,
) => Promise<unknown>;

export type ManagementClientMethodNames =
    | 'createCharacter' | 'importCharacterBytes' | 'pickAndImportCharacters' | 'exportCharacter' | 'deleteCharacter'
    | 'listLlmConnections' | 'loadLlmConnection' | 'saveLlmConnection' | 'deleteLlmConnection'
    | 'readSecretState' | 'writeSecret'
    | 'listRegexScripts' | 'replaceRegexScripts' | 'formatWithRegex'
    | 'listQuickReplySets' | 'saveQuickReplySet' | 'deleteQuickReplySet'
    | 'getSyncStatus' | 'pairTtSyncServer' | 'removeTtSyncServer' | 'runTtSync'
    | 'setLanSyncServerRunning' | 'pairLanSync' | 'runLanSync' | 'removeLanDevice'
    | 'getWindowSnapshot';

export type NativeManagementClient = Pick<NativeShellClient, ManagementClientMethodNames>;

export type PreviewChatBucket = {
    summary: NativeChatSummary;
    stableChatId: string;
    workspaceKey: string;
    messages: NativeChatMessage[];
    states: NativeBranchStateNode[];
};

export type PreviewManagementState = {
    characters: CharacterSummary[];
    characterCards: Map<string, string>;
    chats: Map<string, PreviewChatBucket>;
    regexStore: Record<string, Record<string, unknown>[]>;
    quickReplySets: QuickReplySetItem[];
    llmConnections: LlmConnectionSummary[];
    llmConnectionConfigs: Map<string, LlmConnectionConfig>;
    secrets: Record<string, SecretSlotSummary[]>;
    ttSyncServers: TtSyncServerSummary[];
    lanDevices: LanSyncDeviceSummary[];
    syncStatus: NativeSyncStatus;
    windowSnapshot: WindowSafeAreaInsets | null;
    seq: number;
};

export type PreviewFixtureState = PreviewManagementState & {
    worldBooks: Map<string, { meta: NativeWorldBookSummary; entries: NativeWorldEntry[] }>;
    rawWorldExtras: Map<string, Record<string, unknown>>;
    scopeStore: Map<string, { revision: number; variables: Record<string, unknown> }>;
    chatRevisions: Map<string, number>;
    presets: NativePresetSummary[];
    scripts: NativeScriptItem[];
    agentProfiles: NativeAgentProfileSummary[];
    agentRuns: NativeAgentRunSummary[];
    agentSessions: NativeAgentSessionSummary[];
    mcpServers: NativeMcpServerSummary[];
    settings: NativeSettingsSnapshot;
};

export type PreviewManagementCodecs = {
    slugifyAvatar: (name: string, existing: CharacterSummary[]) => string;
    parseCharacterBytes: (fileName: string, bytes: Uint8Array, existing: CharacterSummary[]) => { summary: CharacterSummary; cardJson: string };
    encodePngWithCard: (cardJson: string) => Uint8Array;
    applyRegexRules: (rules: Record<string, unknown>[], input: { text: string; placement?: number; isMarkdown?: boolean; isPrompt?: boolean; depth?: number }) => string;
};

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
    createCharacter(input: CreateCharacterInput): Promise<CharacterSummary>;
    importCharacterBytes(input: { fileName: string; bytes: Uint8Array }): Promise<CharacterSummary>;
    pickAndImportCharacters(): Promise<CharacterSummary[]>;
    exportCharacter(input: { name: string; format: 'png' | 'json' }): Promise<Uint8Array>;
    deleteCharacter(name: string, options?: { deleteChats?: boolean }): Promise<void>;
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
    listRegexScripts(context: TavernChatContextRef, scope?: 'all' | 'global' | 'preset' | 'character'): Promise<RegexScriptItem[]>;
    replaceRegexScripts(context: TavernChatContextRef, scope: RegexScriptScope, regexes: RegexScriptItem[]): Promise<RegexScriptItem[]>;
    formatWithRegex(context: TavernChatContextRef, input: { text: string; placement: number; isMarkdown?: boolean; isPrompt?: boolean; depth?: number }): Promise<string>;
    listQuickReplySets(): Promise<QuickReplySetItem[]>;
    saveQuickReplySet(set: QuickReplySetItem): Promise<void>;
    deleteQuickReplySet(name: string): Promise<void>;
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
    loadLlmConnection(connectionId: string): Promise<LlmConnectionConfig | null>;
    saveLlmConnection(
        connection: LlmConnectionConfig,
        options?: { createOnly?: boolean; secret?: { key: string; value: string; label?: string } },
    ): Promise<LlmConnectionSummary>;
    deleteLlmConnection(connectionId: string): Promise<void>;
    readSecretState(): Promise<Record<string, SecretSlotSummary[]>>;
    writeSecret(input: { key: string; value: string; label?: string }): Promise<{ id: string; key: string; label?: string }>;
    getSyncStatus(): Promise<NativeSyncStatus>;
    pairTtSyncServer(pairUri: string, locale?: string): Promise<string>;
    removeTtSyncServer(serverDeviceId: string): Promise<void>;
    runTtSync(input: { direction: 'pull' | 'push'; serverDeviceId: string; mode: string; datasetIds?: string[] }): Promise<SyncActionResult>;
    setLanSyncServerRunning(running: boolean): Promise<void>;
    pairLanSync(pairUri: string, locale?: string): Promise<string>;
    runLanSync(input: { direction: 'pull' | 'push'; deviceId: string; datasetIds?: string[] }): Promise<SyncActionResult>;
    removeLanDevice(deviceId: string): Promise<void>;
    getWindowSnapshot(): Promise<WindowSafeAreaInsets | null>;
    getSettings(): Promise<NativeSettingsSnapshot>;
    updateSettings(patch: Partial<NativeSettingsSnapshot>): Promise<NativeSettingsSnapshot>;
    triggerSlash(context: TauriTavernHelperChatContext, command: string): Promise<TauriTavernSlashExecuteResult & { chatVariables?: Record<string, unknown>; globalVariables?: Record<string, unknown> }>;
    substituteParams(context: TauriTavernHelperChatContext, text: string): Promise<string>;
};

export type NativeShellStore = {
    readonly client: NativeShellClient;
    getSnapshot(): NativeShellState;
    subscribe(listener: () => void): () => void;
    bootstrap(options?: { force?: boolean }): Promise<void>;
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
    refreshCharactersAndSelect(avatar?: string | null): Promise<void>;
    refreshLlmConnections(): Promise<void>;
    refreshSyncStatus(): Promise<void>;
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
    refreshAgentAndMcp(options?: { strict?: boolean }): Promise<void>;
    createAgentSession(): Promise<NativeAgentSessionSummary>;
    selectAgentSession(sessionId: string | null): void;
    startAgentSessionRun(sessionId: string, prompt: string): Promise<NativeAgentRunSummary>;
    toggleMcpServer(id: string, enabled: boolean): Promise<void>;
    updateSettings(patch: Partial<NativeSettingsSnapshot>): Promise<void>;
    appendCommandAudit(entry: NativeShellCommandAuditEntry): void;
    dismissScriptViolations(): void;
    clearError(): void;
};
