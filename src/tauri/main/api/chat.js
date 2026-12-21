// @ts-check

import { getActiveChatSnapshot } from '../adapters/st/active-chat-ref.js';
import { createChatStateApi } from './chat-state.js';
import { commitChatMetadataExtension } from '../../../scripts/chat-payload-transport.js';
import { createChatSearchMessages } from './chat-search-messages.js';
import { mustArray, mustNumber, normalizeChatRef, parseJsonLines } from './chat-utils.js';

/**
 * @typedef {{ kind: 'character'; characterId: string; fileName: string }} CharacterChatRef
 * @typedef {{ kind: 'group'; chatId: string }} GroupChatRef
 * @typedef {CharacterChatRef | GroupChatRef} ChatRef
 *
 * @typedef {{
 *   startIndex: number;
 *   totalCount: number;
 *   messages: any[];
 *   cursor: any;
 *   hasMoreBefore: boolean;
 * }} ChatHistoryPage
 */

/**
 * @param {{ safeInvoke: import('../context/types.js').TauriMainContext['safeInvoke']; ref: ChatRef }} deps
 */
function createChatHandle({ safeInvoke, ref }) {
    const normalized = normalizeChatRef(ref);
    const searchMessages = createChatSearchMessages({ safeInvoke, normalized });
    /**
     * @param {string} action
     * @param {Record<string, unknown>} [extra]
     */
    const chatApi = (action, extra) => safeInvoke('chat_api_handle', {
        request: { action, target: normalized, ...extra },
    });

    /** @param {{ includeMetadata?: boolean }} [options] */
    async function summary(options = {}) {
        return chatApi('get_summary', { includeMetadata: Boolean(options?.includeMetadata) });
    }

    async function getMetadata() {
        return chatApi('get_metadata');
    }

    /** @param {{ namespace: string; value: unknown }} options */
    async function setMetadataExtension(options) {
        const namespace = String(options?.namespace || '').trim();
        if (!namespace) {
            throw new Error('namespace is required');
        }

        return commitChatMetadataExtension({ target: normalized, namespace, value: options?.value });
    }

    // Text keeps the value's key order across IPC, which decodes objects into a sorted map.
    /** @param {{ value: unknown }} options */
    function storeValueJson(options) {
        const valueJson = JSON.stringify(options?.value);
        if (typeof valueJson !== 'string') {
            throw new Error('Chat store value is not JSON serializable');
        }
        return valueJson;
    }

    /** @param {{ namespace: string; key: string }} options */
    function requireNamespaceAndKey(options) {
        const namespace = String(options?.namespace || '').trim();
        const key = String(options?.key || '').trim();
        if (!namespace || !key) {
            throw new Error('namespace and key are required');
        }
        return { namespace, key };
    }

    /** @param {{ namespace: string; key: string }} options */
    async function getStoreJson(options) {
        return chatApi('get_store_json', requireNamespaceAndKey(options));
    }

    /**
     * @param {string} action
     * @param {{ namespace: string; key: string; value: unknown }} options
     */
    async function writeStoreJson(action, options) {
        return chatApi(action, { ...requireNamespaceAndKey(options), valueJson: storeValueJson(options) });
    }

    /** @param {{ namespace: string; key: string; newKey: string }} options */
    async function renameStoreKey(options) {
        const namespace = String(options?.namespace || '').trim();
        const key = String(options?.key || '').trim();
        const newKey = String(options?.newKey || '').trim();
        if (!namespace || !key || !newKey) {
            throw new Error('namespace, key, and newKey are required');
        }
        return chatApi('rename_store_key', { namespace, key, newKey });
    }

    /** @param {{ namespace: string; key: string }} options */
    async function deleteStoreJson(options) {
        return chatApi('delete_store_json', requireNamespaceAndKey(options));
    }

    /** @param {{ namespace: string }} options */
    async function listStoreKeys(options) {
        const namespace = String(options?.namespace || '').trim();
        if (!namespace) {
            throw new Error('namespace is required');
        }
        return chatApi('list_store_keys', { namespace });
    }

    /** @param {unknown} [query] */
    async function findLastMessage(query) {
        return chatApi('find_last_message', { query: query ?? {} });
    }

    async function stableId() {
        if (normalized.kind === 'group') {
            return normalized.chatId;
        }

        const value = await safeInvoke('chat_api_handle', {
            request: {
                action: 'get_character_integrity',
                characterName: normalized.characterId,
                fileName: normalized.fileName,
            },
        });
        if (value === null) {
            throw new Error('Chat has no stable identity');
        }
        return value;
    }

    /** @param {{ limit?: number }} [options] */
    async function historyTail(options = {}) {
        const limit = Number(options?.limit || 0);
        if (!Number.isFinite(limit) || limit <= 0) {
            throw new Error('limit must be greater than 0');
        }

        const summaryResult = await summary({ includeMetadata: false });
        const totalCount = mustNumber(summaryResult?.message_count, 'summary.message_count');

        const tail = await safeInvoke('get_chat_payload_tail', {
            target: normalized,
            maxLines: limit,
        });

        const messages = parseJsonLines(mustArray(tail?.lines, 'tail.lines'));
        const startIndex = totalCount - messages.length;

        return {
            startIndex,
            totalCount,
            messages,
            cursor: tail.cursor,
            hasMoreBefore: Boolean(tail.hasMoreBefore),
        };
    }

    /**
     * @param {ChatHistoryPage} page
     * @param {{ limit?: number; pages?: number }} options
     * @param {boolean} requirePages
     */
    function requireHistoryBeforeInput(page, options, requirePages) {
        if (!page || typeof page !== 'object') {
            throw new Error('page is required');
        }

        const limit = Number(options?.limit || 0);
        const pages = requirePages ? Number(options?.pages || 0) : undefined;
        if (!Number.isFinite(limit) || limit <= 0) {
            throw new Error('limit must be greater than 0');
        }
        if (requirePages && (!Number.isFinite(pages) || /** @type {number} */ (pages) <= 0)) {
            throw new Error('pages must be greater than 0');
        }

        const cursor = page.cursor;
        if (!cursor) {
            throw new Error('page.cursor is required');
        }
        return { limit, pages, cursor };
    }

    /**
     * @param {any[]} chunks
     * @param {ChatHistoryPage} page
     * @returns {ChatHistoryPage[]}
     */
    function decodeHistoryChunksBefore(chunks, page) {
        const results = [];
        let nextStartIndex = Number(page.startIndex);
        const totalCount = Number(page.totalCount);

        for (const chunk of chunks) {
            const messages = parseJsonLines(mustArray(chunk?.lines, 'chunk.lines'));
            nextStartIndex -= messages.length;
            results.push({
                startIndex: nextStartIndex,
                totalCount,
                messages,
                cursor: chunk.cursor,
                hasMoreBefore: Boolean(chunk.hasMoreBefore),
            });
        }
        return results;
    }

    /**
     * @param {ChatHistoryPage} page
     * @param {{ limit: number }} options
     * @returns {Promise<ChatHistoryPage>}
     */
    async function historyBefore(page, options) {
        const { limit, cursor } = requireHistoryBeforeInput(page, options, false);
        const chunk = await safeInvoke('get_chat_payload_before', {
            target: normalized,
            cursor,
            maxLines: limit,
        });
        const [result] = decodeHistoryChunksBefore([chunk], page);
        if (!result) {
            throw new Error('Failed to decode chat history chunk');
        }
        return result;
    }

    /**
     * @param {ChatHistoryPage} page
     * @param {{ limit: number; pages: number }} options
     */
    async function historyBeforePages(page, options) {
        const { limit, pages, cursor } = requireHistoryBeforeInput(page, options, true);
        const chunks = await safeInvoke('get_chat_payload_before_pages', {
            target: normalized,
            cursor,
            maxLines: limit,
            maxPages: pages,
        });
        return decodeHistoryChunksBefore(mustArray(chunks, 'chunks'), page);
    }

    /** @param {{ namespace: string; key: string; value: unknown }} options */
    const setStoreJson = (options) => writeStoreJson('set_store_json', options);
    /** @param {{ namespace: string; key: string; value: unknown }} options */
    const updateStoreJson = (options) => writeStoreJson('update_store_json', options);

    return {
        ref: normalized,
        summary,
        stableId,
        searchMessages,
        metadata: {
            get: getMetadata,
            setExtension: setMetadataExtension,
        },
        store: {
            getJson: getStoreJson,
            setJson: setStoreJson,
            updateJson: updateStoreJson,
            updateJSON: updateStoreJson,
            renameKey: renameStoreKey,
            updateKey: renameStoreKey,
            deleteJson: deleteStoreJson,
            listKeys: listStoreKeys,
        },
        locate: {
            findLastMessage,
        },
        history: {
            tail: historyTail,
            before: historyBefore,
            beforePages: historyBeforePages,
        },
    };
}

/**
 * @param {Pick<import('../context/types.js').TauriMainContext, 'safeInvoke'>} deps
 */
function createChatApi({ safeInvoke }) {
    /** @param {ChatRef} ref */
    function open(ref) {
        return createChatHandle({ safeInvoke, ref });
    }

    const current = {
        ref() {
            return getActiveChatSnapshot().ref;
        },
        handle() {
            return open(getActiveChatSnapshot().ref);
        },
        /** @returns {Promise<TauriTavernChatWindowInfo>} */
        async windowInfo() {
            const { ref, windowLength } = getActiveChatSnapshot();
            return {
                mode: 'off',
                chatKind: ref.kind,
                chatRef: ref,
                totalCount: windowLength,
                windowStartIndex: 0,
                windowLength,
            };
        },
    };

    return { open, current, state: createChatStateApi({ safeInvoke }) };
}

/**
 * @param {TauriTavernHostApi} api
 * @param {import('../context/types.js').TauriMainContext} context
 */
export function installChatApi(api, context) {
    api.chat = createChatApi(context);
}
