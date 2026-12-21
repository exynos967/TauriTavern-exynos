import { createChannel as rawCreateChannel, getCurrentWindow as rawGetCurrentWindow, invoke as rawBridgeInvoke } from '../../../../../tauri-bridge.js';
import { extractErrorText } from '../../../../util/command-error-utils.js';
import type {
    NativeAgentProfileSummary, NativeBranchStateNode, NativeChatSummary,
    NativeCommitGenerationMessageResult, NativeCreateChatResult, NativeEjsPreviewResult,
    NativeForkBranchResult, NativeGenerationResult, NativeGenerationStreamHandlers,
    NativePresetSummary, NativeShellClient, NativeSyncStatus, NativeVariableTargetOption,
    NativeWorldBookSummary, NativeWorldSearchHit,
} from '../types.ts';
export { createBridgeAdapter } from './bridgeAdapter.ts';
import {
    asBool, asNum, asStr, asStrArr, decodeJsonPayload, extractPresetNumbers,
    extractPresetsFromSettings, isRecord,
    mapAgentRun, mapAgentSession, mapCharacter, mapChatWindowFloor,
    mapContextPreviewResult, mapEjsPreviewResult, mapLlmConnection, mapMcpServer,
    mapProvenancePieces, mapScript, mapSettingsSnapshot, mapSyncStatus,
    mapVariableSnapshot, mapWorldEntry, normalizePresetApiId, rec, recArr,
    stripPng, toRustWorldEntryPayload,
} from './mappers.ts';
import { createPreviewShellClient } from './previewFixture.ts';
import { drainGenerationStream } from './streamDrain.ts';

export type NativeShellInvokeFn = (command: string, args?: Record<string, unknown>) => Promise<unknown>;
export type NativeShellClientOptions = { forcePreview?: boolean; invoke?: NativeShellInvokeFn };

const TEMPLATE_KEY = 'template' as const;
const bridgeInvoke = rawBridgeInvoke as unknown as NativeShellInvokeFn;
const bridgeGetWindow = rawGetCurrentWindow as unknown as () => unknown;
const bridgeCreateChannel = rawCreateChannel as unknown as (cb: (msg: unknown) => void) => unknown;

function detectLiveTauriRuntime(): boolean {
    if (typeof window === 'undefined') return false;
    if (typeof window.__TAURITAVERN__?.invoke?.safeInvoke === 'function') return true;
    try { bridgeGetWindow(); return true; } catch { /* fall through */ }
    try { bridgeCreateChannel(() => {}); return true; } catch { return false; }
}

async function resolveWorkspaceKey(stableChatId: string, authoritativeKey?: string | null): Promise<string> {
    if (typeof authoritativeKey === 'string' && authoritativeKey.trim()) return authoritativeKey.trim();
    if (!globalThis.crypto?.subtle) {
        throw new Error('Cannot derive chat workspaceKey: authoritative workspaceKey missing and WebCrypto SHA-256 is unavailable.');
    }
    const payload = JSON.stringify({ kind: 'character', stableChatId });
    const digest = await globalThis.crypto.subtle.digest('SHA-256', new TextEncoder().encode(payload));
    const hex = Array.from(new Uint8Array(digest), (b) => b.toString(16).padStart(2, '0')).join('');
    return `chat_${hex.slice(0, 16).toLowerCase()}`;
}

function buildVariableOption(
    option?: Partial<NativeVariableTargetOption>,
    fallbackScope: TauriTavernHelperVariableScope = 'chat',
): Record<string, unknown> {
    return {
        scope: option?.scope ?? fallbackScope,
        ...(option?.messageId !== undefined ? { messageId: option.messageId } : {}),
        ...(option?.swipeId !== undefined ? { swipeId: option.swipeId } : {}),
        ...(option?.scriptTarget ? {
            scriptScopeKind: option.scriptTarget.scope,
            scriptOwnerId: option.scriptTarget.ownerId,
            scriptId: option.scriptTarget.id,
        } : {}),
        ...(option?.extensionId ? { extensionId: option.extensionId } : {}),
    };
}

const formatErr = (reason: unknown): string => extractErrorText(reason) || 'Unknown error';

export function createNativeShellClient(options: NativeShellClientOptions = {}): NativeShellClient {
    const useTauri = !options.forcePreview && (typeof options.invoke === 'function' || detectLiveTauriRuntime());
    if (!useTauri) return createPreviewShellClient();

    const call: NativeShellInvokeFn = options.invoke
        ?? ((cmd, args) => (args === undefined ? bridgeInvoke(cmd) : bridgeInvoke(cmd, args)));
    const locale = () => (typeof navigator !== 'undefined' && navigator.language ? navigator.language : 'en-US');
    const handle = (cmd: string, action: string, fields: Record<string, unknown> = {}) =>
        call(cmd, { request: { action, ...fields } });

    let attachedScriptRuntime: TauriTavernScopedScriptRuntime | null = null;
    const cancelledStreams = new Set<string>();
    const markStreamCancelled = (id: string) => {
        if (!id) return;
        cancelledStreams.add(id);
        while (cancelledStreams.size > 256) {
            const oldest = cancelledStreams.values().next().value;
            if (oldest === undefined) break;
            cancelledStreams.delete(oldest);
        }
    };

    const deleteChatMessages = async (context: TauriTavernHelperChatContext, ids: number[]): Promise<{ deleted: number }> => {
        const res = rec(await handle('tavern_helper_handle', 'delete_chat_messages', { context, ids }));
        return { deleted: asNum(res['deleted'], 0) };
    };
    const insertOrAssignVariables = async (
        context: TauriTavernHelperChatContext,
        variables: Record<string, unknown>,
        option?: NativeVariableTargetOption,
    ) => mapVariableSnapshot(
        await handle('tavern_helper_handle', 'insert_or_assign_variables', { context, variables, option: buildVariableOption(option, option?.scope ?? 'chat') }),
        option?.scope ?? 'chat',
    );
    const deleteVariableAtomic = async (
        context: TauriTavernHelperChatContext,
        path: string,
        option?: NativeVariableTargetOption,
    ) => mapVariableSnapshot(
        await handle('tavern_helper_handle', 'delete_variable', { context, path, option: buildVariableOption(option, option?.scope ?? 'chat') }),
        option?.scope ?? 'chat',
    );
    const runBridgeGenerate = async (
        action: 'generate' | 'generate_raw',
        context: TauriTavernHelperChatContext,
        config?: Record<string, unknown>,
        onStreamToken?: (chunk: { generationId: string; token: string; fullText: string }) => void,
    ): Promise<{ generationId: string; text: string }> => {
        const res = rec(await handle('tavern_helper_handle', action, { context, config: config ?? {}, locale: locale() }));
        const fallbackGenId = `th_${Date.now()}_${Math.random().toString(36).slice(2, 8)}`;
        const streamId = asStr(res['streamId']).trim();
        const effectiveGenId = asStr(res['generationId']).trim() || streamId || fallbackGenId;
        if (asBool(res['streaming']) && streamId) {
            const drained = await drainGenerationStream(
                call,
                streamId,
                { onToken: (delta, fullText) => onStreamToken?.({ generationId: effectiveGenId, token: delta, fullText }) },
                { discardPendingOnComplete: true },
            );
            if (drained.status === 'error') throw new Error(drained.error ?? 'Generation stream failed');
            return { generationId: effectiveGenId, text: drained.text };
        }
        return { generationId: effectiveGenId, text: asStr(res['text']) };
    };

    return {
        mode: 'tauri',
        attachScopedScriptRuntime: (runtime) => { attachedScriptRuntime = runtime; },
        waitForReady: async () => { await call('wait_for_backend_ready'); },
        listCharacters: async () => { const raw = await call('get_all_characters', { shallow: false }); return Array.isArray(raw) ? raw.map(mapCharacter) : []; },
        listCharacterChats: async (characterAvatar) =>
            recArr(await call('list_chat_summaries', { characterFilter: stripPng(characterAvatar), includeMetadata: true })).map((row): NativeChatSummary => {
                const stableId = asStr(row['chat_id']);
                return {
                    fileName: asStr(row['file_name']), characterAvatar, lastMessage: asStr(row['preview']),
                    messageCount: asNum(row['message_count'], 0), updatedAtMs: asNum(row['date'], Date.now()),
                    ...(stableId ? { stableChatId: stableId } : {}),
                };
            }),
        async loadChatMessages(characterAvatar, fileName, maxLines = 200) {
            const stem = stripPng(characterAvatar);
            const win = rec(await call('read_chat_tail_window', { target: { kind: 'character', characterId: stem, fileName }, maxLines, allowNotFound: true }));
            const rawMessages = Array.isArray(win['messages']) ? win['messages'] : [];
            const startIndex = asNum(win['startIndex'], 0);
            const messages = rawMessages.map((floor, offset) => mapChatWindowFloor(floor, startIndex + offset));
            const activeStateRaw = win['activeStateId'];
            return {
                fileName: asStr(win['fileName'], fileName), characterAvatar, stableChatId: asStr(win['stableChatId'], `${stem}/${fileName}`),
                workspaceKey: asStr(win['workspaceKey']), totalMessages: asNum(win['totalMessages'], messages.length),
                startIndex, hasMoreBefore: asBool(win['hasMoreBefore'], startIndex > 0), indexAuthoritative: true, chatRevision: asNum(win['chatRevision'], 0),
                activeStateId: typeof activeStateRaw === 'string' && activeStateRaw.trim() ? activeStateRaw.trim() : null, messages,
            };
        },
        async createCharacterChat(input): Promise<NativeCreateChatResult> {
            const res = rec(await call('create_character_chat', {
                dto: { characterId: stripPng(input.characterAvatar), characterName: input.characterName, fileName: input.fileName, ...(input.firstMes !== undefined ? { firstMes: input.firstMes } : {}) },
            }));
            return { fileName: asStr(res['fileName'], input.fileName), stableChatId: asStr(res['stableChatId']), workspaceKey: asStr(res['workspaceKey']), messageCount: asNum(res['messageCount'], 0) };
        },
        async forkChatBranch(input): Promise<NativeForkBranchResult> {
            const res = rec(await call('fork_character_chat_branch', {
                dto: { characterId: stripPng(input.characterAvatar), sourceFileName: input.sourceFileName, targetFileName: input.targetFileName, upToMessageIndex: input.upToMessageIndex },
            }));
            const activeRaw = res['activeStateId'];
            return {
                fileName: asStr(res['fileName'], input.targetFileName), stableChatId: asStr(res['stableChatId']), workspaceKey: asStr(res['workspaceKey']),
                messageCount: asNum(res['messageCount'], 0), activeStateId: typeof activeRaw === 'string' && activeRaw.trim() ? activeRaw.trim() : null,
                forkedStateCount: asNum(res['forkedStateCount'], 0),
            };
        },
        saveChatMessage: async (context, messageId, content, swipes, swipeId, extra) => {
            await handle('tavern_helper_handle', 'set_chat_messages', {
                context, messages: [{ messageId, message: content, ...(swipes ? { swipes } : {}), ...(typeof swipeId === 'number' ? { swipeId } : {}), ...(extra ? { extra } : {}) }],
            });
        },
        createChatMessage: async (context, message) => {
            await handle('tavern_helper_handle', 'create_chat_messages', {
                context, messages: [{ role: message.role, name: message.name, message: message.content, ...(message.extra ? { extra: message.extra } : {}) }],
            });
        },
        deleteChatMessage: async (context, messageId) => { await deleteChatMessages(context, [messageId]); },
        deleteChatMessages,
        getChatMessagesRaw: async (context, range, opts) => recArr(await handle('tavern_helper_handle', 'get_chat_messages', { context, range, ...(opts ? { options: opts } : {}) })),
        setChatMessagesRaw: async (context, patches) => recArr(await handle('tavern_helper_handle', 'set_chat_messages', { context, messages: patches })),
        createChatMessagesRaw: async (context, messages) => recArr(await handle('tavern_helper_handle', 'create_chat_messages', { context, messages })),
        getLastMessageId: async (context) => asNum(rec(await handle('tavern_helper_handle', 'get_last_message_id', { context }))['lastMessageId'], -1),
        getTavernRegexes: async (context, query) => recArr(await handle('tavern_helper_handle', 'get_tavern_regexes', { context, ...(query ? { query } : {}) })),
        replaceTavernRegexes: async (context, scope, regexes) => recArr(await handle('tavern_helper_handle', 'replace_tavern_regexes', { context, scope, regexes })),
        formatAsTavernRegexedString: async (context, req) =>
            asStr(rec(await handle('tavern_helper_handle', 'format_as_tavern_regexed_string', { context, request: req }))['text'], asStr(req['text'])),
        async streamChatCompletion(input, handlers: NativeGenerationStreamHandlers): Promise<NativeGenerationResult> {
            const streamId = `ns_${Date.now()}_${Math.random().toString(36).slice(2, 8)}`;
            let effectiveStreamId = streamId;
            try {
                handlers.onStart?.(streamId);
                if (cancelledStreams.has(streamId)) {
                    return { status: 'cancelled', generationId: streamId, text: '' };
                }
                const generationType = input.mode === 'continue' ? 'continue' : (input.mode === 'regenerate' ? 'regenerate' : (input.mode === 'impersonate' ? 'impersonate' : 'normal'));
                const charStem = input.context.characterId ? stripPng(input.context.characterId) : undefined;
                const presetName = input.presetName ?? input.context.presetName;
                const compileDto: Record<string, unknown> = {
                    ...(input.context.chatRef ? { chatRef: input.context.chatRef } : {}),
                    stableChatId: input.context.stableChatId ?? '',
                    ...(charStem ? { characterId: charStem } : {}),
                    ...(input.context.characterName ? { activeCharacterName: input.context.characterName } : {}),
                    ...(input.context.userName ? { userName: input.context.userName } : {}),
                    ...(presetName ? { presetName } : {}),
                    ...(input.connectionRef ? { connectionRef: input.connectionRef } : {}),
                    ...(input.modelId ? { modelId: input.modelId } : {}),
                    extraWorldBooks: input.worldBooks ?? [],
                    generationType,
                    continueMode: input.mode === 'continue',
                    ...(input.impersonatePrompt !== undefined ? { impersonatePrompt: input.impersonatePrompt } : {}),
                    ...(input.upToMessageCount !== undefined ? { upToMessageCount: input.upToMessageCount } : {}),
                    includeWorldInfo: true, evaluateEjs: true, readOnlyPreview: input.mode === 'impersonate',
                };
                const startRes = rec(await call('start_compiled_chat_completion_stream', { streamId, dto: compileDto, locale: locale() }));
                effectiveStreamId = asStr(startRes['streamId'], streamId);
                const provenance = rec(startRes['provenance']);
                const compiledPieces = mapProvenancePieces(provenance);
                const totalTokens = asNum(provenance['totalTokens'], compiledPieces.reduce((s, p) => s + p.tokens, 0));
                if (cancelledStreams.has(streamId) || cancelledStreams.has(effectiveStreamId)) {
                    await call('close_generation_stream', { streamId: effectiveStreamId, discardPending: true }).catch(() => {});
                    cancelledStreams.delete(streamId);
                    cancelledStreams.delete(effectiveStreamId);
                    return { status: 'cancelled', generationId: effectiveStreamId, text: '', compiledPieces, totalTokens };
                }
                const rawEffState = startRes['effectiveStateId'];
                const stateId = typeof rawEffState === 'string' && rawEffState.trim() ? rawEffState.trim() : null;
                const nextVars = isRecord(startRes['nextVariables']) ? startRes['nextVariables'] : undefined;
                const nextGlobalVars = isRecord(startRes['nextGlobalVariables']) ? startRes['nextGlobalVariables'] : undefined;

                const drained = await drainGenerationStream(
                    call,
                    effectiveStreamId,
                    {
                        onToken: handlers.onToken,
                        ...(handlers.onReasoning ? { onReasoning: handlers.onReasoning } : {}),
                    },
                    { discardPendingOnComplete: input.mode === 'impersonate' },
                );
                return {
                    status: drained.status, generationId: effectiveStreamId, text: drained.text,
                    ...(drained.reasoning ? { reasoning: drained.reasoning } : {}),
                    ...(drained.error ? { error: drained.error } : {}),
                    stateId, ...(nextVars ? { variables: nextVars } : {}), ...(nextGlobalVars ? { globalVariables: nextGlobalVars } : {}),
                    compiledPieces, totalTokens,
                };
            } finally {
                cancelledStreams.delete(streamId);
                cancelledStreams.delete(effectiveStreamId);
            }
        },
        async commitGenerationMessage(input): Promise<NativeCommitGenerationMessageResult> {
            const res = rec(await call('commit_native_generation_message', {
                dto: {
                    characterId: stripPng(input.characterAvatar),
                    fileName: input.fileName,
                    mode: input.mode,
                    ...(input.targetMessageId !== undefined ? { targetMessageId: input.targetMessageId } : {}),
                    ...(input.streamId ? { streamId: input.streamId } : {}),
                    name: input.name,
                    content: input.content,
                    ...(input.reasoning ? { reasoning: input.reasoning } : {}),
                    ...(input.stateId ? { stateId: input.stateId } : {}),
                    sendDate: input.sendDate,
                },
            }));
            const rawStateId = res['stateId'];
            const stateId = typeof rawStateId === 'string' && rawStateId.trim() ? rawStateId.trim() : null;
            const nextVariables = isRecord(res['nextVariables']) ? res['nextVariables'] : undefined;
            const nextGlobalVariables = isRecord(res['nextGlobalVariables']) ? res['nextGlobalVariables'] : undefined;
            return {
                messageId: asNum(res['messageId'], 0),
                swipeId: asNum(res['swipeId'], 0),
                stateId,
                ...(nextVariables ? { nextVariables } : {}),
                ...(nextGlobalVariables ? { nextGlobalVariables } : {}),
            };
        },
        discardPendingGenerationStream: async (streamId) => {
            await call('close_generation_stream', { streamId, discardPending: true });
        },
        bridgeGenerate: (context, config, onStreamToken) => runBridgeGenerate('generate', context, config, onStreamToken),
        bridgeGenerateRaw: (context, config, onStreamToken) => runBridgeGenerate('generate_raw', context, config, onStreamToken),
        async cancelGeneration(generationId): Promise<{ stopped: boolean }> {
            markStreamCancelled(generationId);
            const [closeRes, cancelRes] = await Promise.allSettled([
                call('close_generation_stream', { streamId: generationId, discardPending: true }),
                call('cancel_generation', { requestId: generationId }),
            ]);
            if (closeRes.status === 'rejected' && cancelRes.status === 'rejected') {
                const reason: unknown = closeRes.reason;
                throw reason instanceof Error ? reason : new Error(formatErr(reason));
            }
            const closedStream = closeRes.status === 'fulfilled' && Boolean(closeRes.value);
            const cancelledReq = cancelRes.status === 'fulfilled' && Boolean(cancelRes.value);
            return { stopped: closedStream || cancelledReq };
        },
        stopGenerationById: async (generationId) => ({
            stoppedIds: asStrArr(rec(await handle('tavern_helper_handle', 'stop_generation_by_id', { generationId }))['stoppedIds']),
        }),
        stopAllGeneration: async () => ({ stoppedIds: asStrArr(rec(await handle('tavern_helper_handle', 'stop_all_generation'))['stoppedIds']) }),
        async listBranchStates(_avatar, _file, stableChatId, workspaceKey) {
            const raw = await handle('chat_state_handle', 'list_states', { workspaceKey: await resolveWorkspaceKey(stableChatId, workspaceKey) });
            return recArr(raw).map((row): NativeBranchStateNode => ({
                stateId: asStr(row['stateId'] ?? row['state_id']), parentStateId: typeof row['parentStateId'] === 'string' ? row['parentStateId'] : null,
                runId: typeof row['runId'] === 'string' ? row['runId'] : null, createdAtMs: asNum(row['createdAtMs'] ?? row['created_at_ms'], Date.now()),
                variables: rec(row['variables']), sceneWorkingSet: rec(row['sceneWorkingSet']),
            }));
        },
        async commitBranchState(input) {
            const row = rec(await handle('chat_state_handle', 'commit_state', {
                workspaceKey: await resolveWorkspaceKey(input.stableChatId, input.workspaceKey),
                parentStateId: input.parentStateId, variables: input.variables, sceneWorkingSet: input.sceneWorkingSet ?? {},
            }));
            return {
                stateId: asStr(row['stateId'], `st_${Date.now()}`), parentStateId: typeof row['parentStateId'] === 'string' ? row['parentStateId'] : input.parentStateId,
                runId: typeof row['runId'] === 'string' ? row['runId'] : null, createdAtMs: asNum(row['createdAtMs'], Date.now()),
                variables: isRecord(row['variables']) ? row['variables'] : input.variables, sceneWorkingSet: rec(row['sceneWorkingSet']),
            };
        },
        getVariables: async (context, option) => mapVariableSnapshot(
            await handle('tavern_helper_handle', 'get_variables', { context, option: buildVariableOption(option, option?.scope ?? 'chat') }),
            option?.scope ?? 'chat',
        ),
        replaceVariables: async (context, variables, option) => mapVariableSnapshot(
            await handle('tavern_helper_handle', 'replace_variables', { context, variables, option: buildVariableOption(option, option?.scope ?? 'chat') }),
            option?.scope ?? 'chat',
        ),
        insertOrAssignVariables,
        deleteVariableAtomic,
        setVariable: (context, scope, key, value, option) => insertOrAssignVariables(context, { [key]: value }, { ...option, scope }),
        deleteVariable: (context, scope, key, option) => deleteVariableAtomic(context, key, { ...option, scope }),
        getGlobalVariables: async () => rec(await handle('chat_state_handle', 'get_global_variables')),
        setGlobalVariables: async (variables) => { await handle('chat_state_handle', 'set_global_variables', { variables }); return variables; },
        listWorldBooks: async () => recArr(await handle('world_info_engine_handle', 'list_books')).map((row): NativeWorldBookSummary => ({
            name: asStr(row['name']), displayName: asStr(row['displayName'], asStr(row['name'])),
            entryCount: asNum(row['entryCount'], 0), revision: asNum(row['revision'], 0), updatedAtMs: asNum(row['updatedAtMs'], Date.now()),
        })),
        listWorldEntries: async (bookName) => { const raw = await handle('world_info_engine_handle', 'list_entries', { bookName }); return Array.isArray(raw) ? raw.map((item) => mapWorldEntry(item, bookName)) : []; },
        async upsertWorldEntry(bookName, input) {
            const rawPrev = await handle('world_info_engine_handle', 'get_entry', { bookName, uid: input.uid });
            const prev = isRecord(rawPrev) ? rawPrev : null;
            return mapWorldEntry(await handle('world_info_engine_handle', 'upsert_entry', { bookName, entry: toRustWorldEntryPayload(bookName, input, prev) }), bookName);
        },
        setLorebookEntriesRaw: async (bookName, entries) => recArr(await handle('tavern_helper_handle', 'set_lorebook_entries', { book: bookName, entries })),
        createLorebookEntriesRaw: async (bookName, entries) => recArr(await handle('tavern_helper_handle', 'create_lorebook_entries', { book: bookName, entries })),
        deleteWorldEntry: async (bookName, uid) => { await handle('world_info_engine_handle', 'delete_entries', { bookName, uids: [uid] }); },
        deleteLorebookEntriesRaw: async (bookName, uids) => ({ deleted: asNum(rec(await handle('tavern_helper_handle', 'delete_lorebook_entries', { book: bookName, uids }))['deleted'], 0) }),
        searchWorldInfo: async (query, opts) => recArr(await handle('world_info_engine_handle', 'search', {
            query, ...(opts?.books ? { books: opts.books } : {}), ...(opts?.modes ? { modes: opts.modes } : {}), topK: opts?.topK ?? 12,
        })).map((hit): NativeWorldSearchHit => ({
            entryRef: asStr(hit['ref'] ?? hit['entryRef']), book: asStr(hit['book']), uid: asNum(hit['uid'], 0), comment: asStr(hit['comment']),
            keys: asStrArr(hit['keys']), score: asNum(hit['score'], 0), sources: asStrArr(hit['sources']), l1Card: asStr(hit['l1Card']), tokenCount: asNum(hit['tokenCount'], 0),
        })),
        syncWorldBookGraph: async (bookName) => { await handle('world_info_engine_handle', 'sync_book_graph', { bookName }); return { synced: true, summary: `Synced graph for ${bookName}` }; },
        syncWorldBookVectors: async (bookName) => { await handle('world_info_engine_handle', 'sync_book_vectors', { bookName }); return { synced: true, summary: `Synced vectors for ${bookName}` }; },
        listPresets: async () => extractPresetsFromSettings(decodeJsonPayload(await call('get_sillytavern_settings'))),
        async savePreset(presetType, name, rawJson): Promise<NativePresetSummary> {
            const apiId = normalizePresetApiId(presetType);
            await call('save_preset', { dto: { name, apiId, preset_json: rawJson } });
            return { presetType: apiId, name, rawJson, ...extractPresetNumbers(rawJson) };
        },
        deletePreset: async (presetType, name) => { await call('delete_preset', { dto: { name, apiId: normalizePresetApiId(presetType) } }); },
        async previewEjsTemplate(input): Promise<NativeEjsPreviewResult> {
            const previewReq: Record<string, unknown> = {
                [TEMPLATE_KEY]: input.source, ...(input.characterName ? { characterName: input.characterName } : {}),
                ...(input.chatFile ? { chatFile: input.chatFile } : {}), ...(input.stableChatId ? { stableChatId: input.stableChatId } : {}),
                ...(input.presetName ? { presetName: input.presetName } : {}), ...(input.activeWorldBooks ? { activeWorldBooks: input.activeWorldBooks } : {}),
            };
            return mapEjsPreviewResult(rec(await handle('prompt_template_handle', 'preview_template', { request: previewReq })));
        },
        async compileContextPreview(input): Promise<NativeEjsPreviewResult> {
            const stem = stripPng(input.characterAvatar);
            return mapContextPreviewResult(rec(await call('compile_chat_context_preview', {
                dto: {
                    chatRef: { kind: 'character', characterId: stem, fileName: input.fileName }, stableChatId: input.stableChatId,
                    activeCharacterName: input.characterName, characterId: stem, ...(input.presetName ? { presetName: input.presetName } : {}),
                    ...(input.connectionRef ? { connectionRef: input.connectionRef } : {}),
                    ...(input.modelId ? { modelId: input.modelId } : {}),
                    extraWorldBooks: input.activeWorldBooks ?? [],
                    readOnlyPreview: true, includeWorldInfo: true, evaluateEjs: true,
                },
            })));
        },
        listScripts: async (context) => { const raw = await handle('tavern_helper_handle', 'list_active_scripts', { context }); return Array.isArray(raw) ? raw.map(mapScript) : []; },
        approveScript: async (target) => mapScript(await handle('tavern_helper_handle', 'approve_script', { scope: target.scope, ownerId: target.ownerId, id: target.id, expectedSha256: target.expectedSha256 })),
        revokeScriptApproval: async (target) => mapScript(await handle('tavern_helper_handle', 'revoke_script_approval', { scope: target.scope, ownerId: target.ownerId, id: target.id })),
        async toggleScriptEnabled(target, enabled) {
            const found = recArr(await handle('tavern_helper_handle', 'list_scope_scripts', { scope: target.scope, ownerId: target.ownerId })).find((s) => asStr(s['id']) === target.id);
            if (!found) throw new Error(`Script not found: ${target.scope}/${target.ownerId}/${target.id}`);
            return mapScript(await handle('tavern_helper_handle', 'upsert_script', { script: { ...found, enabled } }));
        },
        triggerScriptButton(_context, target, buttonName) {
            const runtime = attachedScriptRuntime ?? (typeof window !== 'undefined' ? window.__TAURITAVERN__?.services?.scopedScriptRuntime : undefined);
            if (!runtime || typeof runtime.triggerButton !== 'function') {
                return Promise.reject(new Error(`ScopedScriptRuntime is not attached; cannot dispatch button "${buttonName}" for script "${target.id}".`));
            }
            const mounted = (typeof runtime.getSnapshot === 'function' ? runtime.getSnapshot() : null)?.activeScripts
                .find((s) => s.scopeKind === target.scope && s.ownerId === target.ownerId && s.id === target.id);
            if (!mounted) return Promise.reject(new Error(`Script "${target.id}" (${target.scope}/${target.ownerId}) is not mounted in ScopedScriptRuntime.`));
            if (!mounted.enabled || mounted.effectiveEnabled === false || !mounted.contentSha256 || mounted.approvedSha256 !== mounted.contentSha256) {
                return Promise.reject(new Error(`Script "${mounted.name || target.id}" must be approved and enabled before executing buttons.`));
            }
            const dispatched = runtime.triggerButton({ scope: target.scope, ownerId: target.ownerId, id: target.id }, buttonName);
            if (dispatched === false) {
                return Promise.reject(new Error(`Script "${mounted.name || target.id}" is not actively mounted in ScopedScriptRuntime; button "${buttonName}" was not executed.`));
            }
            return Promise.resolve({ summary: `Dispatched button "${buttonName}" to ${mounted.name || target.id}` });
        },
        listAgentProfiles: async () => recArr(rec(await handle('agent_profile_handle', 'list_profiles'))['profiles']).map((p): NativeAgentProfileSummary => ({
            id: asStr(p['id']), name: asStr(p['displayName'], asStr(p['id'])), description: asStr(p['description']), enabled: asBool(p['directRunnable'], true), modelTarget: 'profile',
        })),
        listAgentRuns: async () => recArr(rec(await handle('agent_run_handle', 'list_runs', { dto: { limit: 25 } }))['runs']).map((r) => mapAgentRun(r, 'default')),
        async listAgentSessions() {
            const res = rec(await handle('agent_session_handle', 'list'));
            const active = new Map<string, string>();
            for (const run of recArr(res['activeRuns'])) { const sid = asStr(run['sessionId']); if (sid) active.set(sid, asStr(run['status'], 'running')); }
            return recArr(res['sessions']).map((s) => mapAgentSession(s, active.get(asStr(s['id']))));
        },
        async createAgentSession() { const res = rec(await handle('agent_session_handle', 'create')); return mapAgentSession(isRecord(res['session']) ? res['session'] : res); },
        async startAgentSessionRun(sessionId, prompt) {
            const profile = rec(await handle('agent_session_handle', 'load_profile'))['profile'];
            if (!isRecord(profile)) throw new Error('Agent Session Profile is not configured; configure a Session Profile before starting a run.');
            const res = rec(await handle('agent_session_handle', 'start_run', { dto: { sessionId, input: { kind: 'message', text: prompt }, profile, generationIntent: { source: 'session' } } }));
            return mapAgentRun(res, asStr(profile['id'], 'session'));
        },
        listMcpServers: async () => recArr(rec(await handle('mcp_handle', 'list_servers'))['servers']).map((s) => mapMcpServer(s)),
        async toggleMcpServer(id, enabled) {
            const s = rec(await handle('mcp_handle', 'set_server_state', { dto: { registrationId: id, state: enabled ? 'active' : 'paused' } }));
            return mapMcpServer({ ...s, state: enabled ? 'active' : 'paused' }, id);
        },
        listLlmConnections: async () => recArr(rec(await handle('llm_connection_handle', 'list'))['connections']).map(mapLlmConnection),
        async getSyncStatus(): Promise<NativeSyncStatus> {
            const [lanRes, devRes, ttRes] = await Promise.allSettled([
                handle('sync_handle', 'lan_get_status'), handle('sync_handle', 'lan_list_devices'), handle('sync_handle', 'tt_list_servers'),
            ]);
            const errs: string[] = [];
            if (lanRes.status === 'rejected') errs.push(`lan_get_status: ${formatErr(lanRes.reason)}`);
            if (devRes.status === 'rejected') errs.push(`lan_list_devices: ${formatErr(devRes.reason)}`);
            if (ttRes.status === 'rejected') errs.push(`tt_list_servers: ${formatErr(ttRes.reason)}`);
            return mapSyncStatus(lanRes.status === 'fulfilled' ? lanRes.value : {}, devRes.status === 'fulfilled' ? devRes.value : [], ttRes.status === 'fulfilled' ? ttRes.value : [], errs.length > 0 ? errs.join('; ') : null);
        },
        getSettings: async () => mapSettingsSnapshot(rec(await call('get_tauritavern_settings'))),
        async updateSettings(patch) {
            const dto: Record<string, unknown> = {};
            if (patch.perfProfile !== undefined) dto['perf_profile'] = patch.perfProfile;
            if (patch.chatVirtualizationEnabled !== undefined) dto['chat_virtualization_enabled'] = patch.chatVirtualizationEnabled;
            if (patch.coldSwipesEnabled !== undefined) dto['cold_swipes_enabled'] = patch.coldSwipesEnabled;
            if (patch.codemirrorEditorEnabled !== undefined) dto['codemirror_editor_enabled'] = patch.codemirrorEditorEnabled;
            if (patch.generationNotificationsEnabled !== undefined) dto['generation_notifications_enabled'] = patch.generationNotificationsEnabled;
            return mapSettingsSnapshot(rec(await call('update_tauritavern_settings', { dto })));
        },
        async triggerSlash(context, command) {
            const o = rec(await handle('tavern_helper_handle', 'trigger_slash', { context, command, locale: locale() }));
            return {
                pipe: asStr(o['pipe']), echoes: asStrArr(o['echoes']), mutatedChat: asBool(o['mutatedChat']),
                mutatedVariables: asBool(o['mutatedVariables']), mutatedWorldInfo: asBool(o['mutatedWorldInfo']),
                triggerRequested: asBool(o['triggerRequested']),
                ...(isRecord(o['chatVariables']) ? { chatVariables: o['chatVariables'] } : {}),
                ...(isRecord(o['globalVariables']) ? { globalVariables: o['globalVariables'] } : {}),
            };
        },
        substituteParams: async (context, text) => asStr(rec(await handle('tavern_helper_handle', 'substitute_params', { context, text }))['text'], text),
    };
}
