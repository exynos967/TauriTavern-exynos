// @ts-check

import { TAVERN_HELPER_EVENTS } from '../services/tavern-helper/protocol.js';

/** @param {string} sseChunk */
function extractDeltaTextFromSseLine(sseChunk) {
    const trimmed = sseChunk.trim();
    if (!trimmed || trimmed === '[DONE]') return '';
    const payload = trimmed.startsWith('data:') ? trimmed.slice(5).trim() : trimmed;
    if (!payload || payload === '[DONE]') return '';
    try {
        const parsed = JSON.parse(payload);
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

/**
 * Installs `window.__TAURITAVERN__.api.promptTemplate` and `window.__TAURITAVERN__.api.tavernHelper`
 * directly backed by Rust `prompt_template_handle` and `tavern_helper_handle` commands.
 *
 * @param {TauriTavernHostApi} api
 * @param {import('../context/types.js').TauriMainContext} context
 */
export function installTavernHelperApi(api, { safeInvoke, loadScript = () => import('../../../script.js') }) {
    /** @type {Map<string, Set<(evt: { type: TauriTavernHelperEventType; args: unknown[] }) => void>>} */
    const subscribers = new Map();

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
        const started = await safeInvoke('tavern_helper_handle', {
            request: {
                action,
                context: chatContext ?? {},
                config,
                locale,
            },
        });
        const generationId = String(started.generationId);
        emitEvent(TAVERN_HELPER_EVENTS.GENERATION_STARTED, generationId);

        if (!started.streaming) {
            const text = String(started.text ?? '');
            emitEvent(TAVERN_HELPER_EVENTS.GENERATION_ENDED, text, generationId);
            return { generationId, text };
        }

        const streamId = String(started.streamId ?? generationId);
        let afterSeq = 0;
        let fullText = '';
        try {
            for (;;) {
                const batch = await safeInvoke('read_generation_stream', {
                    streamId,
                    afterSeq,
                });
                const events = Array.isArray(batch?.events) ? batch.events : [];
                for (const item of events) {
                    if (typeof item?.seq === 'number' && item.seq > afterSeq) {
                        afterSeq = item.seq;
                    }
                    const raw = typeof item?.data === 'string'
                        ? item.data
                        : (typeof item?.chunk === 'string' ? item.chunk : '');
                    const delta = extractDeltaTextFromSseLine(raw);
                    if (delta) {
                        fullText += delta;
                        onStreamToken?.({ generationId, token: delta, fullText });
                        emitEvent(TAVERN_HELPER_EVENTS.STREAM_TOKEN_RECEIVED, fullText, generationId, delta);
                    }
                }
                if (batch?.done || batch?.closed) {
                    if (batch?.error) {
                        throw new Error(String(batch.error));
                    }
                    break;
                }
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
        const expected = chatContext?.chatRef;
        if (expected) {
            const matches = expected.kind === currentRef.kind
                && (expected.kind === 'group'
                    ? expected.chatId === currentRef.chatId
                    : expected.characterId === currentRef.characterId && expected.fileName === currentRef.fileName);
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
            if (res?.applied) {
                emitEvent(TAVERN_HELPER_EVENTS.VARIABLES_UPDATED, res.nextVariables ?? {}, 'chat');
            }
            return res;
        },
    });

    api.tavernHelper = Object.freeze({
        async getVariables(chatContext, option = {}) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'get_variables', context: chatContext ?? {}, option },
            });
        },
        async replaceVariables(chatContext, variables, option = {}) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'replace_variables', context: chatContext ?? {}, variables, option },
            });
            emitEvent(TAVERN_HELPER_EVENTS.VARIABLES_UPDATED, res.variables, res.scope);
            return res;
        },
        async insertOrAssignVariables(chatContext, variables, option = {}) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'insert_or_assign_variables', context: chatContext ?? {}, variables, option },
            });
            emitEvent(TAVERN_HELPER_EVENTS.VARIABLES_UPDATED, res.variables, res.scope);
            return res;
        },
        async deleteVariable(chatContext, path, option = {}) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'delete_variable', context: chatContext ?? {}, path, option },
            });
            emitEvent(TAVERN_HELPER_EVENTS.VARIABLES_UPDATED, res.variables, res.scope);
            return res;
        },
        async getLorebookNames() {
            return safeInvoke('tavern_helper_handle', { request: { action: 'get_lorebook_names' } });
        },
        async getCharLorebooks(characterName) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'get_char_lorebooks', characterName },
            });
        },
        async getCurrentCharPrimaryLorebook(characterName) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'get_char_lorebooks', characterName },
            });
            return res?.primary ?? null;
        },
        async getLorebookEntries(book, filter) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'get_lorebook_entries', book, filter: filter ?? null },
            });
        },
        async setLorebookEntries(book, entries) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'set_lorebook_entries', book, entries },
            });
            emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED, book);
            return res;
        },
        async createLorebookEntries(book, entries) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'create_lorebook_entries', book, entries },
            });
            emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED, book);
            return res;
        },
        async deleteLorebookEntries(book, uids) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'delete_lorebook_entries', book, uids },
            });
            emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED, book);
            return res;
        },
        async getChatMessages(chatContext, range = 'all', options = {}) {
            return safeInvoke('tavern_helper_handle', {
                request: {
                    action: 'get_chat_messages',
                    context: chatContext ?? {},
                    range: String(range),
                    options,
                },
            });
        },
        async setChatMessages(chatContext, messages) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'set_chat_messages', context: chatContext ?? {}, messages },
            });
            emitEvent(TAVERN_HELPER_EVENTS.MESSAGE_UPDATED, res);
            return res;
        },
        async createChatMessages(chatContext, messages) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'create_chat_messages', context: chatContext ?? {}, messages },
            });
            emitEvent(TAVERN_HELPER_EVENTS.MESSAGE_RECEIVED, res);
            return res;
        },
        async deleteChatMessages(chatContext, ids) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'delete_chat_messages', context: chatContext ?? {}, ids },
            });
            emitEvent(TAVERN_HELPER_EVENTS.MESSAGE_DELETED, ids);
            return res;
        },
        async getLastMessageId(chatContext) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'get_last_message_id', context: chatContext ?? {} },
            });
            return Number(res?.lastMessageId ?? -1);
        },
        async getTavernRegexes(chatContext, query = {}) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'get_tavern_regexes', context: chatContext ?? {}, query },
            });
        },
        async replaceTavernRegexes(chatContext, scope, regexes) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'replace_tavern_regexes', context: chatContext ?? {}, scope, regexes },
            });
        },
        async formatAsTavernRegexedString(chatContext, request) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'format_as_tavern_regexed_string', context: chatContext ?? {}, request },
            });
            return String(res?.text ?? '');
        },
        generate: (chatContext, config, onStreamToken) => runGeneration('generate', chatContext, config, onStreamToken),
        generateRaw: (chatContext, config, onStreamToken) => runGeneration('generate_raw', chatContext, config, onStreamToken),
        async stopGenerationById(generationId) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'stop_generation_by_id', generationId },
            });
        },
        async stopAllGeneration() {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'stop_all_generation' },
            });
        },
        async getContextSnapshot(chatContext) {
            return safeInvoke('tavern_helper_handle', {
                request: { action: 'get_context_snapshot', context: chatContext ?? {} },
            });
        },
        async substituteParams(chatContext, text) {
            const res = await safeInvoke('tavern_helper_handle', {
                request: { action: 'substitute_params', context: chatContext ?? {}, text },
            });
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
            if (res?.mutatedVariables) {
                let freshVars = null;
                if (chatContext?.chatRef) {
                    try {
                        const varsRes = await safeInvoke('tavern_helper_handle', {
                            request: {
                                action: 'get_variables',
                                context: chatContext,
                                option: { scope: 'chat' },
                            },
                        });
                        if (varsRes?.variables && typeof varsRes.variables === 'object') {
                            freshVars = varsRes.variables;
                        }
                    } catch {
                        // Fall through without overwriting cached chat variables when lookup fails.
                    }
                }
                emitEvent(TAVERN_HELPER_EVENTS.VARIABLES_UPDATED, freshVars, 'chat');
            }
            if (res?.mutatedWorldInfo) {
                emitEvent(TAVERN_HELPER_EVENTS.WORLDINFO_UPDATED);
            }
            if (res?.mutatedChat) {
                emitEvent(TAVERN_HELPER_EVENTS.MESSAGE_UPDATED);
            }
            return res;
        },
        subscribeEvents,
        emitEvent,
    });
}
