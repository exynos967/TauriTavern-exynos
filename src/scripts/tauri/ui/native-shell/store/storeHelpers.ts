import { extractErrorText } from '../../../../util/command-error-utils.js';
import type {
    NativeBranchStateNode, NativeCharacterSummary, NativeChatMessage, NativeRuntimeHostStatus,
    NativeScriptItem, NativeShellClient, NativeShellState, NativeSwipeTarget,
    NativeVariableSnapshot, NativeVariableTargetOption, ScopedScriptRuntimeSnapshot,
    ScopedScriptViolation, ScopedScriptVisibleButton, ScopedVariableBucket,
} from '../types.ts';

const SANDBOX_HTML_RE = /<(?:!doctype\s+html|html|style|script|div|iframe)\b/iu;
const NON_RETRYABLE_COMMIT_RE = /partial_state_committed|pending compiled generation state|changed concurrently|already committed with different parameters|stream was cancelled/iu;

export const stripPng = (s: string): string => s.replace(/\.png$/iu, '');
export const toErrorMessage = (err: unknown): string => {
    const text = extractErrorText(err);
    return text || 'Unexpected Native Shell error';
};
export const isNonRetryableCommitError = (err: unknown): boolean => {
    if (typeof err === 'object' && err !== null && !Array.isArray(err) && 'Conflict' in err) return true;
    return NON_RETRYABLE_COMMIT_RE.test(toErrorMessage(err));
};
export const detectSandboxHtml = (content: string): boolean => SANDBOX_HTML_RE.test(content);
export const normalizeChatMessages = (raw: NativeChatMessage[]): NativeChatMessage[] => raw.map((m) => ({ ...m, hasSandboxHtml: m.hasSandboxHtml ?? detectSandboxHtml(m.content) }));
export const toScopedBucket = (snap: NativeVariableSnapshot): ScopedVariableBucket => ({ scope: snap.scope, scopeKey: snap.scopeKey, revision: snap.revision, variables: snap.variables, stateId: snap.stateId, error: null, loaded: true });

const makeScriptKey = (scopeKind: TauriTavernScriptScopeKind, ownerId: string, id: string): string => JSON.stringify([scopeKind, ownerId, id]);

export function buildIsolatedChatContext(
    state: Pick<NativeShellState, 'characters' | 'selectedPresetName'>,
    avatar: string | null, fileName: string | null, stableChatId: string | null, lastMessageId: number | null,
): TauriTavernHelperChatContext {
    const charObj = avatar ? state.characters.find((c) => c.avatar === avatar) : undefined; const stem = avatar ? stripPng(avatar) : '';
    return {
        ...(stem && fileName ? { chatRef: { kind: 'character' as const, characterId: stem, fileName } } : {}),
        ...(stableChatId ? { stableChatId } : {}), ...(stem ? { characterId: stem } : {}), ...(charObj?.name ? { characterName: charObj.name } : {}),
        ...(state.selectedPresetName ? { presetName: state.selectedPresetName } : {}), userName: '调查员', ...(lastMessageId !== null ? { messageId: lastMessageId } : {}),
    };
}

export function isScriptExecutable(script: NativeScriptItem | TauriTavernScriptRecord): boolean {
    return script.enabled && script.effectiveEnabled !== false && Boolean(script.contentSha256) && script.approvedSha256 === script.contentSha256;
}

const toScriptRecord = (item: NativeScriptItem): TauriTavernScriptRecord => ({
    id: item.id, scopeKind: item.scopeKind, ownerId: item.ownerId, parentId: null, isFolder: false,
    name: item.name, enabled: item.enabled, effectiveEnabled: item.effectiveEnabled, content: item.content,
    contentSha256: item.contentSha256, approvedSha256: item.approvedSha256, info: item.info,
    buttonEnabled: item.buttonEnabled, buttons: item.buttons.map((b) => ({ name: b.name, visible: b.visible })),
    data: item.data ?? {}, exportWith: { data: true, button: true },
    displayOrder: item.displayOrder ?? 0, updatedAtMs: item.updatedAtMs ?? 0,
});

export function deriveScriptRuntimeSnapshot(scripts: NativeScriptItem[], violations: ScopedScriptViolation[] = []): ScopedScriptRuntimeSnapshot {
    const activeScripts = scripts.map(toScriptRecord);
    const pendingApprovals: TauriTavernScriptRecord[] = [];
    const visibleButtons: ScopedScriptVisibleButton[] = [];
    for (const s of activeScripts) {
        const runnable = s.enabled && s.effectiveEnabled !== false;
        const executable = isScriptExecutable(s);
        if (runnable && !executable) { pendingApprovals.push(s); continue; }
        if (!executable || !s.buttonEnabled) continue;
        const scriptKey = makeScriptKey(s.scopeKind, s.ownerId, s.id);
        for (const btn of s.buttons) if (btn.name && btn.visible !== false) visibleButtons.push({ scriptKey, scopeKind: s.scopeKind, ownerId: s.ownerId, scriptId: s.id, scriptName: s.name || s.id, name: btn.name });
    }
    return { activeScripts, pendingApprovals, visibleButtons, violations: violations.slice() };
}

function readChatRefKey(ctx: TauriTavernHelperChatContext): string {
    const raw: unknown = ctx.chatRef;
    if (typeof raw !== 'object' || raw === null || Array.isArray(raw)) return '';
    const ref = raw as Record<string, unknown>;
    return ref['kind'] === 'character' && typeof ref['characterId'] === 'string' && typeof ref['fileName'] === 'string'
        ? `${ref['characterId']}/${ref['fileName']}` : '';
}

export function buildScopeBucketKey(option: NativeVariableTargetOption, ctx: TauriTavernHelperChatContext): string {
    switch (option.scope) {
        case 'global': return 'global';
        case 'preset': return `preset:${ctx.presetName ?? ''}`;
        case 'character': return `character:${ctx.characterId ?? ctx.characterName ?? ''}`;
        case 'chat': return `chat:${ctx.stableChatId ?? readChatRefKey(ctx)}`;
        case 'message': return `message:${ctx.stableChatId ?? ''}:${option.messageId ?? (typeof ctx.messageId === 'number' ? ctx.messageId : 'latest')}:${option.swipeId ?? ctx.swipeId ?? ''}`;
        case 'script': return `script:${option.scriptTarget?.scope ?? ctx.scriptScopeKind ?? 'global'}:${option.scriptTarget?.ownerId ?? ctx.scriptOwnerId ?? ''}:${option.scriptTarget?.id ?? ctx.scriptId ?? ''}`;
        case 'extension': return `extension:${option.extensionId ?? ctx.extensionId ?? ''}`;
    }
}

export function normalizeScopeOption(scope: TauriTavernHelperVariableScope, option?: Partial<NativeVariableTargetOption>): NativeVariableTargetOption {
    if (scope === 'script' && !option?.scriptTarget?.id?.trim()) throw new Error('Variable scope "script" requires an explicit scriptTarget with a non-empty id.');
    if (scope === 'extension' && !option?.extensionId?.trim()) throw new Error('Variable scope "extension" requires an explicit non-empty extensionId.');
    return {
        scope, ...(option?.messageId !== undefined ? { messageId: option.messageId } : {}),
        ...(option?.swipeId !== undefined ? { swipeId: option.swipeId } : {}),
        ...(option?.scriptTarget !== undefined ? { scriptTarget: option.scriptTarget } : {}),
        ...(option?.extensionId !== undefined ? { extensionId: option.extensionId } : {}),
    };
}

export const resolveSwipeIndex = (msg: NativeChatMessage, target: NativeSwipeTarget): number => {
    const total = msg.swipes.length;
    if (typeof target === 'number') return target < 0 ? ((msg.swipeId + target) % total + total) % total : Math.min(total - 1, Math.max(0, target));
    return 'delta' in target ? ((msg.swipeId + target.delta) % total + total) % total : Math.min(total - 1, Math.max(0, target.swipeId));
};

export function appendWarnings(existing: string[], incoming: string[], max = 20): string[] {
    const next = existing.slice();
    for (const raw of incoming) { const t = raw.trim(); if (t && !next.includes(t)) next.push(t); }
    return next.length > max ? next.slice(next.length - max) : next;
}

export const DEFAULT_RUNTIME_HOST_STATUS: NativeRuntimeHostStatus = {
    scopedRuntimeActive: false, assistantToolsRegistered: false, registeredToolIds: [],
    assistantToolsError: null, toolsAvailability: 'unavailable', disposeSemantics: 'disabled',
};

export const EMPTY_CHAT_RESET = {
    selectedChatFile: null, stableChatId: null, workspaceKey: null, totalMessages: 0, startIndex: 0,
    hasMoreBefore: false, indexAuthoritative: true, chatRevision: 0, messages: [] as NativeChatMessage[], isGenerating: false,
    activeGenerationId: null, streamingMessageId: null, canRetryLastMessage: false, needsChatReload: false,
    branchStates: [] as NativeBranchStateNode[], activeStateId: null, chatVariables: {} as Record<string, unknown>,
    scopedVariables: {} as Record<string, ScopedVariableBucket>, ejsPreview: null, contextPreview: null,
    scripts: [] as NativeScriptItem[], scriptRuntimeSnapshot: deriveScriptRuntimeSnapshot([]), error: null,
};

export const createInitialState = (client: NativeShellClient): NativeShellState => {
    const wide = typeof window === 'undefined' || window.innerWidth === 0 || window.innerWidth > 1024;
    return {
        ...EMPTY_CHAT_RESET, ready: false, loading: false, bootstrapStatus: 'idle', bootstrapWarnings: [],
        mode: client.mode, activeView: 'chat', rightTab: 'state', leftDrawerOpen: wide, rightDrawerOpen: wide,
        theme: 'dark', statusMessage: null, characters: [], selectedCharacterAvatar: null, chats: [],
        isMutatingMessages: false, globalVariables: {}, worldBooks: [], selectedWorldBook: null, worldBookError: null,
        worldEntries: [], worldSearchHits: [], worldSearchQuery: '', presets: [], selectedPresetType: 'openai',
        selectedPresetName: null, selectedConnectionId: null, selectedModelId: '',
        runtimeHostStatus: {
            ...DEFAULT_RUNTIME_HOST_STATUS, registeredToolIds: [],
            ...(client.mode === 'preview' ? { toolsAvailability: 'preview_unavailable' as const } : {}),
        },
        agentProfiles: [], agentRuns: [], agentSessions: [], selectedAgentSessionId: null, mcpServers: [], llmConnections: [],
        syncStatus: { lanRunning: false, deviceName: '', address: null, port: null, syncMode: null, pairedDevices: 0, ttSyncConfigured: false, lastSyncAtMs: null, queryError: null },
        settings: { perfProfile: 'auto', chatVirtualizationEnabled: true, coldSwipesEnabled: true, codemirrorEditorEnabled: true, generationNotificationsEnabled: true, allowKeysExposure: false },
        commandAuditLog: [],
    };
};

export function resolveTargetCharacterAvatar(
    characters: NativeCharacterSummary[],
    preferredAvatar: string | null | undefined,
    currentAvatar: string | null,
): string | null {
    if (preferredAvatar && characters.some((c) => c.avatar === preferredAvatar)) return preferredAvatar;
    if (currentAvatar && characters.some((c) => c.avatar === currentAvatar)) return currentAvatar;
    return characters[0]?.avatar ?? null;
}

export async function loadBootstrapData(
    client: NativeShellClient,
    fallbackState: Pick<NativeShellState, 'syncStatus' | 'settings'>,
) {
    const warnings: string[] = [];
    const soft = async <T,>(label: string, fn: () => Promise<T>, fallback: T): Promise<T> => {
        try { return await fn(); } catch (err) { warnings.push(`${label}: ${toErrorMessage(err)}`); return fallback; }
    };
    await client.waitForReady();
    const characters = await client.listCharacters();
    const [worldBooks, presets, globalVariables, agentProfiles, agentRuns, agentSessions, mcpServers, llmConnections, syncStatus, settings] = await Promise.all([
        soft('worldBooks', () => client.listWorldBooks(), []), soft('presets', () => client.listPresets(), []),
        soft('globalVariables', () => client.getGlobalVariables(), {}), soft('agentProfiles', () => client.listAgentProfiles(), []),
        soft('agentRuns', () => client.listAgentRuns(), []), soft('agentSessions', () => client.listAgentSessions(), []),
        soft('mcpServers', () => client.listMcpServers(), []), soft('llmConnections', () => client.listLlmConnections(), []),
        soft('syncStatus', () => client.getSyncStatus(), fallbackState.syncStatus), soft('settings', () => client.getSettings(), fallbackState.settings),
    ]);
    if (syncStatus.queryError) warnings.push(`sync: ${syncStatus.queryError}`);
    const firstChar = characters[0];
    const firstPreset = presets.find((p) => p.presetType === 'openai') ?? presets[0];
    const firstBook = (firstChar?.worldBook && worldBooks.some((b) => b.name === firstChar.worldBook)) ? firstChar.worldBook : (worldBooks[0]?.name ?? null);
    let worldBookError: string | null = null;
    const worldEntries = firstBook ? await client.listWorldEntries(firstBook).catch((err: unknown) => {
        worldBookError = toErrorMessage(err); warnings.push(`worldEntries(${firstBook}): ${worldBookError}`); return [];
    }) : [];
    return {
        warnings, soft, firstChar,
        initialPatch: {
            characters, worldBooks, selectedWorldBook: firstBook, worldBookError, worldEntries, presets,
            selectedPresetType: firstPreset?.presetType ?? 'openai', selectedPresetName: firstPreset?.name ?? null,
            selectedConnectionId: null, globalVariables, agentProfiles, agentRuns,
            agentSessions, selectedAgentSessionId: agentSessions[0]?.sessionId ?? null, mcpServers, llmConnections, syncStatus, settings,
        } satisfies Partial<NativeShellState>,
    };
}

type AgentAndMcpSlice = Pick<
    NativeShellState,
    'agentProfiles' | 'agentRuns' | 'agentSessions' | 'mcpServers' | 'llmConnections' | 'syncStatus'
>;

export async function loadAgentAndMcpData(
    client: NativeShellClient,
    fallbackState: AgentAndMcpSlice,
): Promise<{ patch: AgentAndMcpSlice; failures: string[] }> {
    const [profilesRes, runsRes, sessionsRes, mcpRes, connRes, syncRes] = await Promise.allSettled([
        client.listAgentProfiles(),
        client.listAgentRuns(),
        client.listAgentSessions(),
        client.listMcpServers(),
        client.listLlmConnections(),
        client.getSyncStatus(),
    ]);
    const failures: string[] = [];
    const pick = <T,>(label: string, res: PromiseSettledResult<T>, fallback: T): T => {
        if (res.status === 'fulfilled') return res.value;
        failures.push(`${label}: ${toErrorMessage(res.reason)}`);
        return fallback;
    };
    const agentProfiles = pick('agentProfiles', profilesRes, fallbackState.agentProfiles);
    const agentRuns = pick('agentRuns', runsRes, fallbackState.agentRuns);
    const agentSessions = pick('agentSessions', sessionsRes, fallbackState.agentSessions);
    const mcpServers = pick('mcpServers', mcpRes, fallbackState.mcpServers);
    const llmConnections = pick('llmConnections', connRes, fallbackState.llmConnections);
    const syncStatus = pick('syncStatus', syncRes, fallbackState.syncStatus);
    if (syncRes.status === 'fulfilled' && syncStatus.queryError?.trim()) {
        failures.push(`syncStatus: ${syncStatus.queryError.trim()}`);
    }
    return {
        patch: { agentProfiles, agentRuns, agentSessions, mcpServers, llmConnections, syncStatus },
        failures,
    };
}
