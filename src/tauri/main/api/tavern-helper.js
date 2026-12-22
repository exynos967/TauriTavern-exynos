// @ts-check

import { consumeGenerationStream } from '../services/ai/generation-stream.js';
import { TAVERN_HELPER_EVENTS, normalizeVariableOptionForIpc, resolveCanonicalScopeKey } from '../services/tavern-helper/protocol.js';
import { createTavernHelperWorldbookAndScriptApi } from './tavern-helper-worldbook-scripts.js';

/** @param {string} jsonPayload */
function extractDeltaTextFromJsonPayload(jsonPayload) {
    const trimmed = jsonPayload.trim();
    if (!trimmed || trimmed === '[DONE]') return '';
    try {
        const parsed = JSON.parse(trimmed);
        const openai = parsed?.choices?.[0]?.delta?.content;
        if (typeof openai === 'string') return openai;
        const claude = parsed?.delta?.text;
        if (typeof claude === 'string') return claude;
        const gemini = parsed?.candidates?.[0]?.content?.parts?.[0]?.text;
        if (typeof gemini === 'string') return gemini;
        if (typeof parsed?.delta === 'string') return parsed.delta;
    } catch {
        // Non-JSON keepalive or comment frame.
    }
    return '';
}

/** @param {string} sseChunk */
function extractDeltaTextFromSseLine(sseChunk) {
    const trimmed = sseChunk.trim();
    if (!trimmed || trimmed === '[DONE]') return '';
    if (!trimmed.includes('\n')) {
        const payload = trimmed.startsWith('data:') ? trimmed.slice(5).trim() : trimmed;
        return extractDeltaTextFromJsonPayload(payload);
    }
    const direct = extractDeltaTextFromJsonPayload(trimmed);
    if (direct) return direct;
    let combined = '';
    for (const line of trimmed.split(/\r?\n/)) {
        const stripped = line.trim();
        if (!stripped.startsWith('data:')) continue;
        combined += extractDeltaTextFromJsonPayload(stripped.slice(5));
    }
    return combined;
}

/**
 * Installs `window.__TAURITAVERN__.api.promptTemplate` and `window.__TAURITAVERN__.api.tavernHelper`
 * directly backed by Rust `prompt_template_handle` and `tavern_helper_handle` commands.
 *
 * @param {TauriTavernHostApi} api
 * @param {Pick<import('../context/types.js').TauriMainContext, 'safeInvoke'> & { loadScript?: () => Promise<{ saveChatConditional: () => Promise<unknown>; saveMetadata: () => Promise<unknown> }> }} context
 */
export function installTavernHelperApi(api, { safeInvoke, loadScript = () => import('../../../script.js') }) {
    /** @type {Map<string, Set<(evt: { type: TauriTavernHelperEventType; args: unknown[] }) => void>>} */
    const subscribers = new Map();
    /** @type {Set<(payload: Record<string, unknown>) => void>} */
    const mirrorSyncListeners = new Set();
    /** @type {TauriTavernSettingsRevisionSyncHandler | null} */
    let settingsRevisionSyncHandler = null;

    /** @param {TauriTavernSettingsRevisionSyncHandler | null | undefined} fn */
    function setSettingsRevisionSyncHandler(fn) {
        settingsRevisionSyncHandler = typeof fn === 'function' ? fn : null;
    }

    /** @param {unknown} transition @param {Record<string, unknown> | null} [nextGlobals] */
    function notifySettingsRevisionTransition(transition, nextGlobals = null) {
        if (!transition || typeof transition !== 'object' || typeof settingsRevisionSyncHandler !== 'function') return;
        try {
            settingsRevisionSyncHandler(/** @type {TauriTavernSettingsRevisionTransition} */ (transition), nextGlobals);
        } catch (err) {
            console.error('[TavernHelperApi] settingsRevisionSyncHandler error:', err);
        }
    }

    /** @param {Record<string, any> | null | undefined} res @param {Record<string, unknown> | null} [reconciledGlobals] */
    function syncSettingsRevision(res, reconciledGlobals = null) {
        if (!res || typeof res !== 'object' || typeof settingsRevisionSyncHandler !== 'function') return;
        const list = Array.isArray(res.settingsRevisionTransitions) ? res.settingsRevisionTransitions : [];
        if (list.length > 0) {
            for (let i = 0; i < list.length; i += 1) {
                notifySettingsRevisionTransition(list[i], i === list.length - 1 ? reconciledGlobals : null);
            }
            return;
        }
        if (res.settingsRevisionTransition) {
            notifySettingsRevisionTransition(res.settingsRevisionTransition, reconciledGlobals);
        }
    }

    /** @param {Record<string, any> | null | undefined} res @returns {Record<string, unknown> | null} */
    function extractNextGlobalsFromResponse(res) {
        if (!res || typeof res !== 'object') return null;
        if (res.nextGlobalVariables && typeof res.nextGlobalVariables === 'object' && !Array.isArray(res.nextGlobalVariables)) {
            return res.nextGlobalVariables;
        }
        if (Array.isArray(res.committedScopes)) {
            const globalEntry = res.committedScopes.find((e) => e && typeof e === 'object' && e.scope === 'global' && e.variables && typeof e.variables === 'object' && !Array.isArray(e.variables));
            if (globalEntry) return globalEntry.variables;
        }
        if (res.scope === 'global' && res.variables && typeof res.variables === 'object' && !Array.isArray(res.variables)) {
            return res.variables;
        }
        if (res.globalVariables && typeof res.globalVariables === 'object' && !Array.isArray(res.globalVariables)) {
            return res.globalVariables;
        }
        return null;
    }

    /** @param {Record<string, unknown>} payload */
    function emitMirrorSync(payload) {
        if (!payload || typeof payload !== 'object') return;
        for (const fn of Array.from(mirrorSyncListeners)) {
            try { fn(payload); } catch (err) { console.error('[TavernHelperApi] mirrorSync listener error:', err); }
        }
    }

    /** @param {(payload: Record<string, unknown>) => void} listener */
    function onMirrorSync(listener) {
        if (typeof listener !== 'function') throw new TypeError('TavernHelper mirrorSync listener must be a function');
        mirrorSyncListeners.add(listener);
        return () => { mirrorSyncListeners.delete(listener); };
    }

    /**
     * Broadcasts an authoritative scoped mirror update over the dedicated `mirrorSync`
     * channel and notifies `VARIABLES_UPDATED` event subscribers.
     * Never emits an empty `'chat:'` scope key.
     *
     * @param {TauriTavernHelperChatContext | undefined} chatContext
     * @param {Record<string, unknown> | undefined} option
     * @param {Record<string, any>} res
     */
    function notifyVariableMutation(chatContext, option, res) {
        const result = res && typeof res === 'object' ? res : {};
        const scope = typeof result.scope === 'string' && result.scope
            ? result.scope
            : String(option?.type ?? option?.scope ?? 'chat');
        const scopeKey = typeof result.scopeKey === 'string' && result.scopeKey
            ? result.scopeKey
            : resolveCanonicalScopeKey(chatContext, option, result);
        const revision = typeof result.revision === 'number' && Number.isFinite(result.revision) && result.revision >= 0
            ? result.revision
            : undefined;
        /** @type {Record<string, unknown>} */
        const variables = result.variables && typeof result.variables === 'object' ? result.variables : {};
        syncSettingsRevision(result, scope === 'global' ? variables : extractNextGlobalsFromResponse(result));
        if (scopeKey && !(scope === 'chat' && scopeKey === 'chat:')) {
            /** @type {Record<string, unknown>} */
            const syncPayload = {
                scopeKey,
                scope,
                ...(revision !== undefined ? { revision } : {}),
                variables,
                ...(typeof result.resolvedMessageId === 'number' ? { resolvedMessageId: result.resolvedMessageId } : {}),
                ...(typeof result.resolvedSwipeId === 'number' ? { resolvedSwipeId: result.resolvedSwipeId } : {}),
            };
            emitMirrorSync(syncPayload);
            emitEvent(TAVERN_HELPER_EVENTS.VARIABLES_UPDATED, variables, scope, {
                scopeKey,
                ...(revision !== undefined ? { revision } : {}),
            });
        }
        return { ...result, scope, scopeKey, variables, ...(revision !== undefined ? { revision } : {}) };
    }

    /** @param {unknown} committedScopes @returns {boolean} */
    function emitCommittedScopes(committedScopes) {
        if (!Array.isArray(committedScopes) || committedScopes.length === 0) return false;
        let emitted = false;
        for (const rawEntry of committedScopes) {
            if (!rawEntry || typeof rawEntry !== 'object') continue;
            const entry = /** @type {Record<string, any>} */ (rawEntry);
            const scopeKey = typeof entry.scopeKey === 'string' ? entry.scopeKey.trim() : '';
            const scope = typeof entry.scope === 'string' && entry.scope ? entry.scope : 'chat';
            if (!scopeKey || (scope === 'chat' && scopeKey === 'chat:')) continue;
            const hasRev = typeof entry.revision === 'number' && Number.isFinite(entry.revision) && entry.revision >= 0;
            const variables = entry.variables && typeof entry.variables === 'object' && !Array.isArray(entry.variables) ? entry.variables : {};
            /** @type {Record<string, unknown>} */
            const syncPayload = {
                scopeKey, scope, ...(hasRev ? { revision: entry.revision } : {}), variables,
                ...(typeof entry.resolvedMessageId === 'number' ? { resolvedMessageId: entry.resolvedMessageId } : {}),
                ...(typeof entry.resolvedSwipeId === 'number' ? { resolvedSwipeId: entry.resolvedSwipeId } : {}),
            };
            emitMirrorSync(syncPayload);
            emitEvent(TAVERN_HELPER_EVENTS.VARIABLES_UPDATED, variables, scope, { scopeKey, ...(hasRev ? { revision: entry.revision } : {}) });
            emitted = true;
        }
        return emitted;
    }

    /** @param {Record<string, any> | undefined} request @param {Record<string, any> | undefined} res */
    function notifyOutputSideEffects(request, res) {
        syncSettingsRevision(res, extractNextGlobalsFromResponse(res));
        if (!res?.applied) return;
        if (Array.isArray(res.committedScopes) && res.committedScopes.length > 0) {
            emitCommittedScopes(res.committedScopes);
            return;
        }
        const req = request && typeof request === 'object' ? request : {};
        /** @type {TauriTavernHelperChatContext} */
        const fallbackCtx = req.context && typeof req.context === 'object'
            ? req.context
            : {
                ...(typeof req.stableChatId === 'string' ? { stableChatId: req.stableChatId } : {}),
                ...(typeof req.characterName === 'string' ? { characterId: req.characterName, characterName: req.characterName } : {}),
                ...(typeof req.messageIndex === 'number' ? { messageId: req.messageIndex } : {}),
                ...(typeof req.swipeId === 'number' ? { swipeId: req.swipeId } : {}),
                ...(typeof req.groupId === 'string' && req.groupId
                    ? { chatRef: { kind: 'group', chatId: req.groupId } }
                    : (typeof req.characterName === 'string' && req.characterName && typeof req.chatFile === 'string' && req.chatFile
                        ? { chatRef: { kind: 'character', characterId: req.characterName, fileName: req.chatFile } }
                        : {})),
            };
        const resolvedKey = typeof res.scopeKey === 'string' && res.scopeKey.trim()
            ? res.scopeKey.trim()
            : resolveCanonicalScopeKey(fallbackCtx, { scope: 'chat' });
        if (!resolvedKey || resolvedKey === 'chat:') return;
        notifyVariableMutation(fallbackCtx, { scope: 'chat' }, {
            scope: 'chat',
            scopeKey: resolvedKey,
            variables: res.nextVariables ?? {},
            ...(typeof res.revision === 'number' ? { revision: res.revision } : {}),
        });
    }

    /**
     * @param {TauriTavernHelperEventType} type
     * @param {...unknown} args
     */
    function emitEvent(type, ...args) {
        const payload = { type, args };
        for (const key of [type, '*']) {
            const set = subscribers.get(key);
            if (!set) continue;
            for (const fn of Array.from(set)) {
                try {
                    fn(payload);
                } catch (err) {
                    console.error('[TavernHelperApi] subscriber error:', err);
                }
            }
        }
    }

    /**
     * @param {TauriTavernHelperEventType | '*'} type
     * @param {(event: { type: TauriTavernHelperEventType; args: unknown[] }) => void} handler
     */
    function subscribeEvents(type, handler) {
        if (typeof handler !== 'function') {
            throw new TypeError('TavernHelper event handler must be a function');
        }
        let set = subscribers.get(type);
        if (!set) {
            set = new Set();
            subscribers.set(type, set);
        }
        set.add(handler);
        return () => {
            set.delete(handler);
        };
    }

    /**
     * @param {'generate' | 'generate_raw'} action
     * @param {TauriTavernHelperChatContext} chatContext
     * @param {Record<string, unknown>} [config]
     * @param {(chunk: { generationId: string; token: string; fullText: string }) => void} [onStreamToken]
     */
    async function runGeneration(action, chatContext, config = {}, onStreamToken) {
        const locale = globalThis.navigator?.language || 'en-US';
        const effectiveConfig = action === 'generate'
            && config?.evaluateEjs === undefined
            && config?.evaluate_ejs === undefined
            ? {
                ...config,
                evaluateEjs: !Boolean(globalThis.SillyTavern?.getContext?.()?.isPromptTemplateDelegatedToThirdParty?.()),
            }
            : config;
        const started = await safeInvoke('tavern_helper_handle', {
            request: { action, context: chatContext ?? {}, config: effectiveConfig, locale },
        });
        emitCommittedScopes(started?.committedScopes);
        syncSettingsRevision(started, extractNextGlobalsFromResponse(started));
        const generationId = String(started.generationId);
        emitEvent(TAVERN_HELPER_EVENTS.GENERATION_STARTED, generationId);

        if (!started.streaming) {
            const text = String(started.text ?? '');
            emitEvent(TAVERN_HELPER_EVENTS.GENERATION_ENDED, text, generationId);
            return { generationId, text };
        }

        const streamId = String(started.streamId ?? generationId);
        let fullText = '';
        let finished = false;
        /** @type {Error | null} */
        let streamError = null;
        try {
            await consumeGenerationStream({
                safeInvoke,
                streamId,
                isClosed: () => finished,
                onEvent: (event) => {
                    if (event.type === 'chunk') {
                        const delta = extractDeltaTextFromSseLine(String(event.data ?? ''));
                        if (delta) {
                            fullText += delta;
                            onStreamToken?.({ generationId, token: delta, fullText });
                            emitEvent(TAVERN_HELPER_EVENTS.STREAM_TOKEN_RECEIVED, fullText, generationId, delta);
                        }
                        return;
                    }
                    if (event.type === 'done') {
                        finished = true;
                        return;
                    }
                    if (event.type === 'error') {
                        streamError = new Error(String(event.message || 'Generation stream failed'));
                        finished = true;
                    }
                },
            });
            if (streamError) {
                throw streamError;
            }
        } finally {
            await safeInvoke('close_generation_stream', { streamId }).catch(() => {});
            emitEvent(TAVERN_HELPER_EVENTS.GENERATION_ENDED, fullText, generationId);
        }
        return { generationId, text: fullText };
    }

    /**
     * Verifies the currently open chat matches `chatContext.chatRef` (when supplied) before
     * dispatching to the unified host chat/metadata save queue so saves never silently no-op
     * or write to a different chat.
     *
     * @param {TauriTavernHelperChatContext | undefined} chatContext
     * @param {'saveChat' | 'saveMetadata'} operation
     */
    async function loadActiveChatScriptForSave(chatContext, operation) {
        const currentRef = api.chat?.current?.ref?.() ?? null;
        if (!currentRef) {
            throw new Error(`tavern_helper.${operation}_no_active_chat: no active chat is open to persist`);
        }
        const expected = /** @type {TauriTavernChatRef | undefined} */ (chatContext?.chatRef);
        if (expected) {
            const matches = expected.kind === 'group' && currentRef.kind === 'group'
                ? expected.chatId === currentRef.chatId
                : expected.kind === 'character' && currentRef.kind === 'character'
                    && expected.characterId === currentRef.characterId && expected.fileName === currentRef.fileName;
            if (!matches) {
                throw new Error(`tavern_helper.${operation}_chat_mismatch: sandbox chatRef does not match the active chat`);
            }
        }
        return loadScript();
    }

    api.promptTemplate = Object.freeze({
        async previewTemplate(request) {
            return safeInvoke('prompt_template_handle', {
                request: { action: 'preview_template', request },
            });
        },
        async applyOutputSideEffects(request) {
            const res = await safeInvoke('prompt_template_handle', {
                request: { action: 'apply_output_side_effects', request },
            });
            notifyOutputSideEffects(request, res);
            return res;
        },
    });

    const worldbookAndScriptApi = createTavernHelperWorldbookAndScriptApi({ safeInvoke, emitEvent, notifySettingsRevisionTransition });
    /** @type {TauriTavernHelperApi} */
    const tavernHelper = {
        async getVariables(chatContext, option = {}) {
            const opt = normalizeVariableOptionForIpc(option);
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'get_variables', context: chatContext ?? {}, option: opt },
            });
        },
        async replaceVariables(chatContext, variables, option = {}) {
            const opt = normalizeVariableOptionForIpc(option);
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'replace_variables', context: chatContext ?? {}, variables, option: opt },
            });
            return notifyVariableMutation(chatContext, opt, res);
        },
        async insertOrAssignVariables(chatContext, variables, option = {}) {
            const opt = normalizeVariableOptionForIpc(option);
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'insert_or_assign_variables', context: chatContext ?? {}, variables, option: opt },
            });
            return notifyVariableMutation(chatContext, opt, res);
        },
        async insertVariables(chatContext, variables, option = {}) {
            const opt = normalizeVariableOptionForIpc(option);
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'insert_variables', context: chatContext ?? {}, variables, option: opt },
            });
            return notifyVariableMutation(chatContext, opt, res);
        },
        async deleteVariable(chatContext, path, option = {}) {
            const opt = normalizeVariableOptionForIpc(option);
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'delete_variable', context: chatContext ?? {}, path, option: opt },
            });
            return notifyVariableMutation(chatContext, opt, res);
        },
        ...worldbookAndScriptApi,
        createOrReplaceWorldbook: (book, entries) => worldbookAndScriptApi.createOrReplaceWorldbook(book, /** @type {Record<string, unknown>[]} */ (entries)),
        replaceWorldbook: (book, entries) => worldbookAndScriptApi.replaceWorldbook(book, /** @type {Record<string, unknown>[]} */ (entries)),
        replaceScriptTrees: (target, trees, options) => worldbookAndScriptApi.replaceScriptTrees(target, /** @type {TauriTavernScriptRecord[] | undefined} */ (trees), options),
        async getChatMessages(chatContext, range = 'all', options = {}) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'get_chat_messages', context: chatContext ?? {}, range: String(range), options },
            });
        },
        async setChatMessages(chatContext, messages) {
            const res = await safeInvoke('tavern_helper_handle', { request: { action: 'set_chat_messages', context: chatContext ?? {}, messages } });
            emitEvent(TAVERN_HELPER_EVENTS.MESSAGE_UPDATED, res);
            return res;
        },
        async createChatMessages(chatContext, messages) {
            const res = await safeInvoke('tavern_helper_handle', { request: { action: 'create_chat_messages', context: chatContext ?? {}, messages } });
            emitEvent(TAVERN_HELPER_EVENTS.MESSAGE_RECEIVED, res);
            return res;
        },
        async deleteChatMessages(chatContext, ids) {
            const res = await safeInvoke('tavern_helper_handle', { request: { action: 'delete_chat_messages', context: chatContext ?? {}, ids } });
            emitEvent(TAVERN_HELPER_EVENTS.MESSAGE_DELETED, ids);
            return res;
        },
        async getLastMessageId(chatContext) {
            const res = await safeInvoke('tavern_helper_handle', { request: { action: 'get_last_message_id', context: chatContext ?? {} } });
            return Number(res?.lastMessageId ?? -1);
        },
        async getTavernRegexes(chatContext, query = {}) {
            return safeInvoke('tavern_helper_handle', { request: { action: 'get_tavern_regexes', context: chatContext ?? {}, query } });
        },
        async replaceTavernRegexes(chatContext, scope, regexes) {
            return safeInvoke('tavern_helper_handle', { request: { action: 'replace_tavern_regexes', context: chatContext ?? {}, scope, regexes } });
        },
        async formatAsTavernRegexedString(chatContext, request) {
            const res = await safeInvoke('tavern_helper_handle', { request: { action: 'format_as_tavern_regexed_string', context: chatContext ?? {}, request } });
            return String(res?.text ?? '');
        },
        generate: (chatContext, config, onStreamToken) => runGeneration('generate', chatContext, config, onStreamToken),
        generateRaw: (chatContext, config, onStreamToken) => runGeneration('generate_raw', chatContext, config, onStreamToken),
        async stopGenerationById(generationId) {
            return safeInvoke('tavern_helper_handle', { request: { action: 'stop_generation_by_id', generationId } });
        },
        async stopAllGeneration() {
            return safeInvoke('tavern_helper_handle', { request: { action: 'stop_all_generation' } });
        },
        async getContextSnapshot(chatContext) {
            return safeInvoke('tavern_helper_handle', { request: { action: 'get_context_snapshot', context: chatContext ?? {} } });
        },
        async substituteParams(chatContext, text) {
            const res = await safeInvoke('tavern_helper_handle', { request: { action: 'substitute_params', context: chatContext ?? {}, text } });
            return String(res?.text ?? '');
        },
        async saveChat(chatContext) {
            const script = await loadActiveChatScriptForSave(chatContext, 'saveChat');
            await script.saveChatConditional();
        },
        async saveMetadata(chatContext) {
            const script = await loadActiveChatScriptForSave(chatContext, 'saveMetadata');
            await script.saveMetadata();
        },
        async triggerSlash(chatContext, command) {
            const locale = globalThis.navigator?.language || 'en-US';
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'trigger_slash', context: chatContext ?? {}, command, locale },
            });
            emitCommittedScopes(res?.committedScopes);
            syncSettingsRevision(res, extractNextGlobalsFromResponse(res));
            if (res?.mutatedWorldInfo) {
                emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED);
            }
            if (res?.mutatedChat) {
                emitEvent(TAVERN_HELPER_EVENTS.MESSAGE_UPDATED);
            }
            return res;
        },
        setSettingsRevisionSyncHandler,
        subscribeEvents,
        emitEvent,
        onMirrorSync,
        emitMirrorSync,
    };
    api.tavernHelper = Object.freeze(tavernHelper);
}
