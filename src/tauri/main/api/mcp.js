// @ts-check

import { getSillyTavernLocale } from '../adapters/st/sillytavern-i18n.js';

// The Rust command DTOs own input validation; this module only maps the Host ABI onto commands.

/** @returns {TauriTavernMcpTestCallOutcome} */
function cancelledBeforeSend() {
    return {
        outcome: 'not_sent',
        code: 'mcp.call_cancelled_before_send',
        message: 'The tool request was cancelled before it started',
    };
}

/** @param {string | { registrationId: string }} input */
function registrationDto(input) {
    return { registrationId: typeof input === 'string' ? input : input?.registrationId };
}

/**
 * @param {{ safeInvoke: import('../context/types.js').TauriMainContext['safeInvoke'] }} deps
 * @returns {TauriTavernMcpApi}
 */
function createMcpApi({ safeInvoke }) {
    /** @param {string} action @param {unknown} [dto] */
    const mcp = (action, dto) => safeInvoke('mcp_handle', {
        request: dto === undefined ? { action } : { action, dto },
    });
    /** @param {string} action @param {unknown} [dto] */
    const mcpNetwork = (action, dto) => safeInvoke('mcp_network_handle', {
        request: { action, dto, locale: getSillyTavernLocale() },
    });

    return {
        servers: {
            list: async () => mcp('list_servers'),
            create: async (input) => mcp('create_server', input),
            update: async (input) => mcp('update_server', input),
            setState: async (input) => mcp('set_server_state', input),
            remove: async (input) => mcp('remove_server', registrationDto(input)),
            discover: async (input) => mcpNetwork('discover_tools', registrationDto(input)),
            refresh: async (input) => mcpNetwork('refresh_tools', registrationDto(input)),
        },
        tools: {
            setPermission: async (input) => mcp('set_tool_permission', input),
            setDescriptionOverride: async (input) => mcp('set_tool_description_override', input),
            testCall: async (input, options = {}) => {
                const signal = options?.signal;
                if (signal?.aborted) {
                    return cancelledBeforeSend();
                }

                const callId = globalThis.crypto.randomUUID();
                // Bind the request at call time: the start acknowledgement below yields first.
                const dto = { ...input, callId };
                const cancel = () => {
                    void mcp('cancel_test_call', { callId })
                        .catch(error => console.debug('Failed to stop MCP test call:', error));
                };

                // The acknowledgement closes the cancel-before-register race without
                // retaining cancellation tombstones in the backend.
                await mcp('start_test_call', { callId });
                if (signal?.aborted) {
                    cancel();
                    return cancelledBeforeSend();
                }

                /** @type {(() => void) | null} */
                let abortHandler = null;
                if (signal) {
                    abortHandler = cancel;
                    signal.addEventListener('abort', abortHandler, { once: true });
                }

                try {
                    return await mcpNetwork('test_tool_call', dto);
                } catch (error) {
                    // Also releases the start acknowledgement when the backend rejects the input.
                    cancel();
                    throw error;
                } finally {
                    if (signal && abortHandler) {
                        signal.removeEventListener('abort', abortHandler);
                    }
                }
            },
        },
    };
}

/**
 * @param {TauriTavernHostApi} api
 * @param {import('../context/types.js').TauriMainContext} context
 */
export function installMcpApi(api, context) {
    api.mcp = createMcpApi(context);
}
