// @ts-check

import { emitLlmConnectionsChanged } from '../../../scripts/tauritavern/agent/llm-connection-events.js';
import { createActionHandle, requireNonEmptyString, requirePlainObject } from './api-helpers.js';

/**
 * @param {{ safeInvoke: (command: string, args?: any) => Promise<any> }} deps
 */
function createLlmConnectionsApi({ safeInvoke }) {
    const connectionHandle = createActionHandle(safeInvoke, 'llm_connection_handle');

    async function list() {
        return connectionHandle('list');
    }

    async function load(input) {
        const connectionId = requireNonEmptyString(input?.connectionId ?? input?.connection_id ?? input, 'connectionId');
        return connectionHandle('load', { connectionId });
    }

    async function save(input) {
        const connection = requirePlainObject(input?.connection ?? input, 'connection');
        const result = await connectionHandle('save', { connection });
        emitLlmConnectionsChanged();
        return result;
    }

    async function deleteConnection(input) {
        const connectionId = requireNonEmptyString(input?.connectionId ?? input?.connection_id ?? input, 'connectionId');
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
