// @ts-check

import { openWorldInfoEntry as openWorldInfoEntryAdapter } from '../adapters/st/world-info.js';
import {
    getLastWorldInfoActivation,
    installWorldInfoActivationFeed,
    subscribeWorldInfoActivations,
} from '../services/world-info/activation-feed.js';

/**
 * @param {any} ref
 */
function normalizeWorldInfoEntryRef(ref) {
    if (!ref || typeof ref !== 'object') {
        throw new Error('WorldInfo entry ref must be an object');
    }

    const world = typeof ref.world === 'string' ? ref.world : '';
    if (world === '') {
        throw new Error('world is required');
    }

    const rawUid = ref.uid;
    if (rawUid === null || rawUid === undefined) {
        throw new Error('uid is required');
    }

    const uid = typeof rawUid === 'number' ? rawUid : String(rawUid).trim();
    if (uid === '') {
        throw new Error('uid is required');
    }

    return { world, uid };
}

function createWorldInfoApi() {
    installWorldInfoActivationFeed();

    return {
        async getLastActivation() {
            return getLastWorldInfoActivation();
        },
        async subscribeActivations(handler) {
            return subscribeWorldInfoActivations(handler);
        },
        async openEntry(ref) {
            const normalized = normalizeWorldInfoEntryRef(ref);
            return {
                opened: await openWorldInfoEntryAdapter(normalized),
            };
        },
    };
}

/** @param {TauriTavernHostApi} api */
export function installWorldInfoApi(api, context) {
    api.worldInfo = { ...createWorldInfoApi(), engine: createWorldInfoEngineApi(context) };
}

function createWorldInfoEngineApi(context) {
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
    };
}
