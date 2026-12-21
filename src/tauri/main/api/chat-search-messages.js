// @ts-check

/**
 * @typedef {{
 *   query?: string;
 *   limit?: number;
 *   filters?: TauriTavernChatMessageSearchFilters;
 * }} ChatSearchMessagesOptions
 */

/**
 * @param {{
 *   safeInvoke: import('../context/types.js').TauriMainContext['safeInvoke'];
 *   normalized: TauriTavernChatRef;
 * }} deps
 */
export function createChatSearchMessages({ safeInvoke, normalized }) {
    /**
     * @param {ChatSearchMessagesOptions} [options]
     * @returns {Promise<TauriTavernChatMessageSearchHit[]>}
     */
    return async function searchMessages(options = {}) {
        const query = String(options?.query || '').trim();
        if (!query) {
            throw new Error('query is required');
        }

        const limit = Number(options?.limit ?? 20);
        if (!Number.isFinite(limit) || limit <= 0) {
            throw new Error('limit must be greater than 0');
        }

        return safeInvoke('chat_api_handle', {
            request: {
                action: 'search_messages',
                target: normalized,
                query: {
                    query,
                    limit,
                    filters: options?.filters,
                },
            },
        });
    };
}
