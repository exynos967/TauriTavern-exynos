// @ts-check

import { emitLlmConnectionsChanged } from '../../../scripts/tauritavern/agent/llm-connection-events.js';
import { requireNonEmptyString, requirePlainObject } from './api-helpers.js';

/**
 * @typedef {string | { connectionId: string } | { connection_id: string }} ConnectionIdInput
 * @typedef {TauriTavernLlmConnectionDefinition | { connection: TauriTavernLlmConnectionDefinition }} SaveConnectionInput
 */

/** @param {ConnectionIdInput} input */
function resolveConnectionId(input) {
    if (typeof input === 'string') {
        return requireNonEmptyString(input, 'connectionId');
    }
    const raw = input && typeof input === 'object'
        ? ('connectionId' in input ? input.connectionId : undefined)
            ?? ('connection_id' in input ? input.connection_id : undefined)
            ?? input
        : input;
    return requireNonEmptyString(raw, 'connectionId');
}

/**
 * @param {Pick<import('../context/types.js').TauriMainContext, 'safeInvoke'>} deps
 */
function createLlmConnectionsApi({ safeInvoke }) {
    /**
     * @param {string} action
     * @param {unknown} [dto]
     */
    const connectionHandle = (action, dto) => safeInvoke('llm_connection_handle', {
        request: dto === undefined ? { action } : { action, dto },
    });

    async function list() {
        return connectionHandle('list');
    }

    /** @param {ConnectionIdInput} input */
    async function load(input) {
        const connectionId = resolveConnectionId(input);
        return connectionHandle('load', { connectionId });
    }

    /** @param {SaveConnectionInput} input */
    async function save(input) {
        const candidate = input && typeof input === 'object' && 'connection' in input
            ? input.connection ?? input
            : input;
        const connection = requirePlainObject(candidate, 'connection');
        const result = await connectionHandle('save', { connection });
        emitLlmConnectionsChanged();
        return result;
    }

    /** @param {ConnectionIdInput} input */
    async function deleteConnection(input) {
        const connectionId = resolveConnectionId(input);
        const result = await connectionHandle('delete', { connectionId });
        emitLlmConnectionsChanged();
        return result;
    }

    return {
        list,
        load,
        save,
        delete: deleteConnection,
    };
}

/**
 * @param {TauriTavernHostApi} api
 * @param {import('../context/types.js').TauriMainContext} context
 */
export function installLlmConnectionsApi(api, context) {
    api.llmConnections = createLlmConnectionsApi(context);
}
