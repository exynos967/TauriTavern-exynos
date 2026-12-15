// @ts-check

import { getActiveChatSnapshot } from '../adapters/st/active-chat-ref.js';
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
 * @param {{ safeInvoke: (command: any, args?: any) => Promise<any>; ref: ChatRef }} deps
 */
function createChatHandle({ safeInvoke, ref }) {
    const normalized = normalizeChatRef(ref);
    const searchMessages = createChatSearchMessages({ safeInvoke, normalized });

    async function summary(options = {}) {
        return safeInvoke('chat_api_handle', {
            request: {
                action: 'get_summary',
                target: normalized,
                includeMetadata: Boolean(options?.includeMetadata),
            },
        });
    }

    async function getMetadata() {
        return safeInvoke('chat_api_handle', {
            request: { action: 'get_metadata', target: normalized },
        });
    }

    async function setMetadataExtension(options) {
        const namespace = String(options?.namespace || '').trim();
        if (!namespace) {
            throw new Error('namespace is required');
        }

        return commitChatMetadataExtension({ target: normalized, namespace, value: options?.value });
    }

    // Text keeps the value's key order across IPC, which decodes objects into a sorted map.
    function storeValueJson(options) {
        const valueJson = JSON.stringify(options?.value);
        if (typeof valueJson !== 'string') {
            throw new Error('Chat store value is not JSON serializable');
        }
        return valueJson;
    }

    function requireNamespaceAndKey(options) {
        const namespace = String(options?.namespace || '').trim();
        const key = String(options?.key || '').trim();
        if (!namespace || !key) {
            throw new Error('namespace and key are required');
        }
        return { namespace, key };
    }

    async function getStoreJson(options) {
        const { namespace, key } = requireNamespaceAndKey(options);
        return safeInvoke('chat_api_handle', {
            request: { action: 'get_store_json', target: normalized, namespace, key },
        });
    }

    async function setStoreJson(options) {
        const { namespace, key } = requireNamespaceAndKey(options);
        return safeInvoke('chat_api_handle', {
            request: {
                action: 'set_store_json',
                target: normalized,
                namespace,
                key,
                valueJson: storeValueJson(options),
            },
        });
    }

    async function updateStoreJson(options) {
        const { namespace, key } = requireNamespaceAndKey(options);
        return safeInvoke('chat_api_handle', {
            request: {
                action: 'update_store_json',
                target: normalized,
                namespace,
                key,
                valueJson: storeValueJson(options),
            },
        });
    }

    async function renameStoreKey(options) {
        const namespace = String(options?.namespace || '').trim();
        const key = String(options?.key || '').trim();
        const newKey = String(options?.newKey || '').trim();
        if (!namespace || !key || !newKey) {
            throw new Error('namespace, key, and newKey are required');
        }
        return safeInvoke('chat_api_handle', {
            request: { action: 'rename_store_key', target: normalized, namespace, key, newKey },
        });
    }

    async function deleteStoreJson(options) {
        const { namespace, key } = requireNamespaceAndKey(options);
        return safeInvoke('chat_api_handle', {
            request: { action: 'delete_store_json', target: normalized, namespace, key },
        });
    }

    async function listStoreKeys(options) {
        const namespace = String(options?.namespace || '').trim();
        if (!namespace) {
            throw new Error('namespace is required');
        }
        return safeInvoke('chat_api_handle', {
            request: { action: 'list_store_keys', target: normalized, namespace },
        });
    }

    async function findLastMessage(query) {
        return safeInvoke('chat_api_handle', {
            request: { action: 'find_last_message', target: normalized, query: query ?? {} },
        });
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
     * @param {{ limit: number }} options
     * @returns {Promise<ChatHistoryPage>}
     */
    async function historyBefore(page, options) {
        if (!page || typeof page !== 'object') {
            throw new Error('page is required');
        }

        const limit = Number(options?.limit || 0);
        if (!Number.isFinite(limit) || limit <= 0) {
            throw new Error('limit must be greater than 0');
        }

        const cursor = page.cursor;
        if (!cursor) {
            throw new Error('page.cursor is required');
        }

        const chunk = await safeInvoke('get_chat_payload_before', {
            target: normalized,
            cursor,
            maxLines: limit,
        });

        const messages = parseJsonLines(mustArray(chunk?.lines, 'chunk.lines'));
        const startIndex = Number(page.startIndex) - messages.length;

        return {
            startIndex,
            totalCount: Number(page.totalCount),
            messages,
            cursor: chunk.cursor,
            hasMoreBefore: Boolean(chunk.hasMoreBefore),
        };
    }

    /**
     * @param {ChatHistoryPage} page
     * @param {{ limit: number; pages: number }} options
     */
    async function historyBeforePages(page, options) {
        if (!page || typeof page !== 'object') {
            throw new Error('page is required');
        }

        const limit = Number(options?.limit || 0);
        const pages = Number(options?.pages || 0);
        if (!Number.isFinite(limit) || limit <= 0) {
            throw new Error('limit must be greater than 0');
        }
        if (!Number.isFinite(pages) || pages <= 0) {
            throw new Error('pages must be greater than 0');
        }

        const cursor = page.cursor;
        if (!cursor) {
            throw new Error('page.cursor is required');
        }

        const chunks = await safeInvoke('get_chat_payload_before_pages', {
            target: normalized,
            cursor,
            maxLines: limit,
            maxPages: pages,
        });

        const results = [];
        let nextStartIndex = Number(page.startIndex);

        for (const chunk of mustArray(chunks, 'chunks')) {
            const messages = parseJsonLines(mustArray(chunk?.lines, 'chunk.lines'));
            nextStartIndex -= messages.length;
            results.push({
                startIndex: nextStartIndex,
                totalCount: Number(page.totalCount),
                messages,
                cursor: chunk.cursor,
                hasMoreBefore: Boolean(chunk.hasMoreBefore),
            });
        }

        return results;
    }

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
 * @param {{ safeInvoke: (command: any, args?: any) => Promise<any> }} deps
 */
function createChatApi({ safeInvoke }) {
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

    return { open, current };
}

/**
 * @param {TauriTavernHostApi} api
 * @param {import('../context/types.js').TauriMainContext} context
 */
export function installChatApi(api, context) {
    api.chat = createChatApi(context);
}
