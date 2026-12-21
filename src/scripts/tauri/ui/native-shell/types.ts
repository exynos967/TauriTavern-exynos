import type {
    ScopedScriptRuntimeSnapshot,
    ScopedScriptViolation,
    ScopedScriptVisibleButton,
} from '../../../../tauri/main/services/tavern-helper/scoped-script-runtime.js';

export type {
    ScopedScriptRuntimeSnapshot,
    ScopedScriptViolation,
    ScopedScriptVisibleButton,
};
export type {
    CharacterSummary,
    CreateCharacterInput,
    LanSyncDeviceSummary,
    LlmConnectionConfig,
    LlmConnectionSecretRef,
    LlmConnectionSummary,
    NativeShellClient,
    NativeShellStore,
    NativeStreamCompletionInput,
    PreviewFixtureState,
    QuickReplyEntryItem,
    QuickReplySetItem,
    RegexScriptItem,
    RegexScriptScope,
    SecretSlotSummary,
    SyncActionResult,
    TavernChatContextRef,
    TtSyncServerSummary,
    WindowSafeAreaInsets,
} from './clientTypes.ts';

export type NativeShellView = 'chat' | 'worldinfo' | 'presets' | 'scripts' | 'agent' | 'settings';
export type RightInspectorTab = 'assistant' | 'state' | 'provenance';
export type ShellTheme = 'dark' | 'light';
export type NativeShellMode = 'tauri' | 'preview';
export type NativeBootstrapStatus = 'idle' | 'loading' | 'ready' | 'degraded' | 'failed';
export type NativeWorldSearchMode = 'keyword' | 'fts' | 'vector' | 'graph';
export type NativeScriptScopeKind = TauriTavernScriptScopeKind;
export type NativeGenerationStatus = 'completed' | 'cancelled' | 'error';
export type NativeProvenanceSegment = 'static_prefix' | 'history' | 'ephemeral_tail';

export type NativeCharacterSummary = {
    avatar: string;
    name: string;
    description: string;
    firstMes: string;
    tags: string[];
    worldBook: string | null;
    chatCount: number | null;
    dateAdded: number;
};

export type NativeChatSummary = {
    fileName: string;
    characterAvatar: string;
    lastMessage: string;
    messageCount: number;
    updatedAtMs: number;
    stableChatId?: string;
};

export type NativeChatMessage = {
    id: string;
    /** Exact 0-based absolute Rust chat message index. Never a tail-window offset. */
    messageId: number;
    role: 'user' | 'assistant' | 'system';
    name: string;
    content: string;
    reasoning?: string;
    swipes: string[];
    swipeId: number;
    swipeStateIds?: Array<string | null>;
    swipeReasonings?: Array<string | null>;
    sendDate: string;
    isSystem?: boolean;
    stateId?: string | null;
    hasSandboxHtml?: boolean;
};

export type NativeChatPayload = {
    fileName: string;
    characterAvatar: string;
    stableChatId: string;
    workspaceKey: string;
    totalMessages: number;
    startIndex: number;
    hasMoreBefore: boolean;
    indexAuthoritative: boolean;
    chatRevision?: number;
    activeStateId?: string | null;
    messages: NativeChatMessage[];
};

export type NativeForkBranchResult = {
    fileName: string;
    stableChatId: string;
    workspaceKey: string;
    messageCount: number;
    activeStateId: string | null;
    forkedStateCount: number;
};

export type NativeCreateChatResult = {
    fileName: string;
    stableChatId: string;
    workspaceKey: string;
    messageCount: number;
};

export type NativeBranchStateNode = {
    stateId: string;
    parentStateId: string | null;
    runId: string | null;
    createdAtMs: number;
    variables: Record<string, unknown>;
    sceneWorkingSet: Record<string, unknown>;
};

export type NativeVariableTargetOption = {
    scope: TauriTavernHelperVariableScope;
    messageId?: number;
    swipeId?: number;
    scriptTarget?: NativeScriptTarget;
    extensionId?: string;
};

export type NativeVariableSnapshot = {
    scope: TauriTavernHelperVariableScope;
    scopeKey: string;
    revision: number;
    variables: Record<string, unknown>;
    stateId: string | null;
    resolvedMessageId?: number | null;
    resolvedSwipeId?: number | null;
};

export type ScopedVariableBucket = {
    scope: TauriTavernHelperVariableScope;
    scopeKey: string;
    revision: number;
    variables: Record<string, unknown>;
    stateId: string | null;
    error: string | null;
    loaded: boolean;
};

export type NativeWorldBookSummary = {
    name: string;
    displayName: string;
    entryCount: number;
    revision: number;
    updatedAtMs: number;
};

export type NativeWorldEntry = {
    bookName: string;
    uid: number;
    displayOrder: number;
    comment: string;
    keys: string[];
    secondaryKeys: string[];
    content: string;
    l1Card: string;
    l1Source: 'auto' | 'manual' | 'llm';
    disabled: boolean;
    constant: boolean;
    position: number;
    depth: number;
    inclusionGroup: string;
    tokenCount: number;
};

export type NativeWorldEntryUpsertInput = {
    uid: number;
    comment: string;
    keys: string[];
    secondaryKeys?: string[];
    content: string;
    l1Card?: string;
    l1Source?: 'auto' | 'manual' | 'llm';
    disabled?: boolean;
    constant?: boolean;
    position?: number;
    depth?: number;
    displayOrder?: number;
    inclusionGroup?: string;
};

export type NativeWorldSearchHit = {
    entryRef: string;
    book: string;
    uid: number;
    comment: string;
    keys: string[];
    score: number;
    sources: string[];
    l1Card: string;
    tokenCount: number;
};

export type NativePresetSummary = {
    presetType: string;
    name: string;
    temperature: number;
    topP: number;
    maxContext: number;
    maxTokens: number;
    rawJson: string;
};

export type NativeCompiledPiece = {
    label: string;
    segment: NativeProvenanceSegment;
    sourceKind?: string;
    tokens: number;
    preview: string;
};

export type NativeTemplateInject = {
    id: string;
    content: string;
    role: string;
    priority: number;
    staticPrefix: boolean;
    persistent: boolean;
    source?: string;
};

export type NativeEjsPreviewResult = {
    renderedText: string;
    durationMs?: number;
    diagnostics: string[];
    injects?: NativeTemplateInject[];
    mutations: Array<{ scope: string; key: string; value: unknown }>;
    compiledPieces?: NativeCompiledPiece[];
    totalTokens?: number;
};

export type NativeScriptItem = {
    id: string;
    scopeKind: NativeScriptScopeKind;
    ownerId: string;
    name: string;
    enabled: boolean;
    effectiveEnabled: boolean;
    content: string;
    contentSha256: string;
    approvedSha256: string | null;
    buttonEnabled: boolean;
    buttons: Array<{ name: string; visible: boolean }>;
    info: string;
    data?: Record<string, unknown>;
    displayOrder?: number;
    updatedAtMs?: number;
};

export type NativeScriptTarget = {
    scope: NativeScriptScopeKind;
    ownerId: string;
    id: string;
};

export type NativeScriptApproveTarget = NativeScriptTarget & {
    expectedSha256: string;
};

export type NativeAgentProfileSummary = {
    id: string;
    name: string;
    description: string;
    enabled: boolean;
    modelTarget: string;
};

export type NativeAgentRunSummary = {
    runId: string;
    profileId: string;
    status: string;
    createdAtMs: number;
    summary: string;
};

export type NativeAgentSessionSummary = {
    sessionId: string;
    title: string;
    updatedAtMs: number;
    messageCount: number;
    status: string;
};

export type NativeMcpServerSummary = {
    id: string;
    name: string;
    endpoint: string;
    enabled: boolean;
    permissionCount: number;
    discoveredToolCount: number | null;
    status: string;
};

export type NativeLlmConnectionSummary = {
    id: string;
    name: string;
    source: string;
    apiFormat: string | null;
    description: string;
    endpoint: string | null;
    statusLabel: string;
};

export type NativeSyncStatus = {
    lanRunning: boolean;
    deviceName: string;
    address: string | null;
    port: number | null;
    syncMode: string | null;
    pairedDevices: number;
    ttSyncConfigured: boolean;
    lastSyncAtMs: number | null;
    queryError: string | null;
    ttSyncServers?: import('./clientTypes.ts').TtSyncServerSummary[];
    lanDevices?: import('./clientTypes.ts').LanSyncDeviceSummary[];
};

export type NativeSettingsSnapshot = {
    perfProfile: string;
    chatVirtualizationEnabled: boolean;
    coldSwipesEnabled: boolean;
    codemirrorEditorEnabled: boolean;
    generationNotificationsEnabled: boolean;
    allowKeysExposure: boolean;
};

export type NativeShellCommandResult = {
    ok: boolean;
    command: string;
    summary: string;
    data?: unknown;
    error?: string;
};

export type NativeShellCommandAuditEntry = {
    id: string;
    timestampMs: number;
    command: string;
    args: Record<string, unknown>;
    ok: boolean;
    summary: string;
};

export type NativeShellCommandDefinition = {
    name: string;
    description: string;
    requiresHumanConfirmation?: boolean;
    parametersSchema: Record<string, TauriTavernJsonValue>;
};

export type NativeSendMessageOptions = {
    mode?: 'chat' | 'continue' | 'regenerate';
    presetName?: string;
    connectionRef?: string;
    modelId?: string;
};

export type NativeCommitGenerationMessageInput = {
    characterAvatar: string;
    fileName: string;
    mode: 'chat' | 'continue' | 'regenerate';
    targetMessageId?: number;
    streamId?: string;
    name: string;
    content: string;
    reasoning?: string;
    stateId?: string | null;
    sendDate: string;
};

export type NativeCommitGenerationMessageResult = {
    messageId: number;
    swipeId: number;
    stateId: string | null;
    nextVariables?: Record<string, unknown>;
    nextGlobalVariables?: Record<string, unknown>;
};

export type NativeRuntimeHostStatus = {
    scopedRuntimeActive: boolean;
    assistantToolsRegistered: boolean;
    registeredToolIds: string[];
    assistantToolsError: string | null;
    toolsAvailability: 'registered' | 'preview_unavailable' | 'unavailable' | 'error';
    disposeSemantics: 'disabled' | 'unregistered';
};

export type NativeSwipeTarget =
    | number
    | { delta: number }
    | { swipeId: number };

export type NativeGenerationStreamHandlers = {
    onStart?: (generationId: string) => void;
    onToken: (delta: string, fullText: string) => void;
    onReasoning?: (reasoning: string) => void;
};

export type NativeGenerationResult = {
    status: NativeGenerationStatus;
    generationId: string;
    text: string;
    reasoning?: string;
    error?: string;
    stateId?: string | null;
    variables?: Record<string, unknown>;
    globalVariables?: Record<string, unknown>;
    compiledPieces?: NativeCompiledPiece[];
    totalTokens?: number;
};

export type NativeShellState = {
    ready: boolean;
    loading: boolean;
    bootstrapStatus: NativeBootstrapStatus;
    bootstrapWarnings: string[];
    mode: NativeShellMode;
    activeView: NativeShellView;
    rightTab: RightInspectorTab;
    leftDrawerOpen: boolean;
    rightDrawerOpen: boolean;
    theme: ShellTheme;
    error: string | null;
    statusMessage: string | null;
    characters: NativeCharacterSummary[];
    selectedCharacterAvatar: string | null;
    chats: NativeChatSummary[];
    selectedChatFile: string | null;
    stableChatId: string | null;
    workspaceKey: string | null;
    totalMessages: number;
    startIndex: number;
    hasMoreBefore: boolean;
    indexAuthoritative: boolean;
    chatRevision: number;
    messages: NativeChatMessage[];
    isGenerating: boolean;
    isMutatingMessages: boolean;
    activeGenerationId: string | null;
    streamingMessageId: string | null;
    canRetryLastMessage: boolean;
    needsChatReload: boolean;
    branchStates: NativeBranchStateNode[];
    activeStateId: string | null;
    chatVariables: Record<string, unknown>;
    globalVariables: Record<string, unknown>;
    scopedVariables: Record<string, ScopedVariableBucket>;
    worldBooks: NativeWorldBookSummary[];
    selectedWorldBook: string | null;
    worldBookError: string | null;
    worldEntries: NativeWorldEntry[];
    worldSearchHits: NativeWorldSearchHit[];
    worldSearchQuery: string;
    presets: NativePresetSummary[];
    selectedPresetType: string;
    selectedPresetName: string | null;
    selectedConnectionId: string | null;
    selectedModelId: string;
    ejsPreview: NativeEjsPreviewResult | null;
    contextPreview: NativeEjsPreviewResult | null;
    scripts: NativeScriptItem[];
    scriptRuntimeSnapshot: ScopedScriptRuntimeSnapshot;
    runtimeHostStatus: NativeRuntimeHostStatus;
    agentProfiles: NativeAgentProfileSummary[];
    agentRuns: NativeAgentRunSummary[];
    agentSessions: NativeAgentSessionSummary[];
    selectedAgentSessionId: string | null;
    mcpServers: NativeMcpServerSummary[];
    llmConnections: NativeLlmConnectionSummary[];
    syncStatus: NativeSyncStatus;
    settings: NativeSettingsSnapshot;
    commandAuditLog: NativeShellCommandAuditEntry[];
};

export type NativeShellCommandBus = {
    listDefinitions(): NativeShellCommandDefinition[];
    execute(command: string, args?: Record<string, unknown>, options?: { signal?: AbortSignal; caller?: 'user' | 'assistant' }): Promise<NativeShellCommandResult>;
};
