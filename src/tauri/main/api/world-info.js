// @ts-check

import { openWorldInfoEntry as openWorldInfoEntryAdapter } from '../adapters/st/world-info.js';
import {
    getLastWorldInfoActivation,
    installWorldInfoActivationFeed,
    subscribeWorldInfoActivations,
} from '../services/world-info/activation-feed.js';

/**
 * @param {unknown} ref
 * @returns {TauriTavernWorldInfoEntryRef}
 */
function normalizeWorldInfoEntryRef(ref) {
    if (!ref || typeof ref !== 'object') {
        throw new Error('WorldInfo entry ref must be an object');
    }

    const record = /** @type {{ world?: unknown; uid?: unknown }} */ (ref);
    const world = typeof record.world === 'string' ? record.world : '';
    if (world === '') {
        throw new Error('world is required');
    }

    const rawUid = record.uid;
    if (rawUid === null || rawUid === undefined) {
        throw new Error('uid is required');
    }

    const uid = typeof rawUid === 'number' ? rawUid : String(rawUid).trim();
    if (uid === '') {
        throw new Error('uid is required');
    }

    return { world, uid };
}

/** @returns {Omit<TauriTavernWorldInfoApi, 'engine'>} */
function createWorldInfoApi() {
    installWorldInfoActivationFeed();

    return {
        async getLastActivation() {
            return getLastWorldInfoActivation();
        },
        async subscribeActivations(handler) {
            const unsubscribe = subscribeWorldInfoActivations(handler);
            return () => {
                unsubscribe();
            };
        },
        async openEntry(ref) {
            const normalized = normalizeWorldInfoEntryRef(ref);
            return {
                opened: await openWorldInfoEntryAdapter(normalized),
            };
        },
    };
}

/**
 * @param {TauriTavernHostApi} api
 * @param {Pick<import('../context/types.js').TauriMainContext, 'safeInvoke'>} context
 */
export function installWorldInfoApi(api, context) {
    api.worldInfo = { ...createWorldInfoApi(), engine: createWorldInfoEngineApi(context) };
}

/**
 * @param {Pick<import('../context/types.js').TauriMainContext, 'safeInvoke'>} context
 * @returns {TauriTavernWorldInfoApi['engine']}
 */
function createWorldInfoEngineApi(context) {
    /** @param {string} action @param {Record<string, unknown>} [fields] */
    const request = (action, fields = {}) => context.safeInvoke('world_info_engine_handle', { request: { action, ...fields } });
    return {
        listBooks: () => request('list_books'),
        listEntries: (bookName) => request('list_entries', { bookName }),
        getEntry: (bookName, uid) => request('get_entry', { bookName, uid }),
        updateEntryL1: (options) => request('update_entry_l1', options),
        syncBookVectors: (options) => request('sync_book_vectors', options),
        syncBookGraph: (bookName) => request('sync_book_graph', { bookName }),
        listCatalog: (options = {}) => request('list_catalog', options),
        search: (options) => request('search', options),
        readEntries: (entries) => request('read_entries', { entries }),
        getCompilerStatus: (books) => request('compiler_status', books ? { books } : {}),
        compileBook: (options) => request('compile_book', options),
    };
}
