// @ts-check

import { extractErrorText } from '../../../scripts/util/command-error-utils.js';
import { createChannel } from '../../../tauri-bridge.js';
import { encodeBytesToBase64 } from '../binary-utils.js';
import { createActionHandle } from './api-helpers.js';

/**
 * @param {{
 *   safeInvoke: (command: string, args?: any) => Promise<any>;
 *   channelFactory?: (onmessage: (event: any) => void) => any;
 * }} deps
 * @returns {TauriTavernAgentToolsApi}
 */
export function createAgentToolsApi({ safeInvoke, channelFactory = createChannel }) {
    const profileHandle = createActionHandle(safeInvoke, 'agent_profile_handle');
    return {
        list(options) {
            return profileHandle('list_tools', options);
        },
        setEnabled(toolId, enabled) {
            return safeInvoke('set_agent_extension_tool_enabled', { dto: { toolId, enabled } });
        },
        unregister(toolId) {
            return safeInvoke('unregister_agent_extension_tool', { toolId });
        },
        async register(definition, execute) {
            if (typeof execute !== 'function') throw new TypeError('An extension tool execute function is required');
            /** @type {Map<string, AbortController>} */
            const pending = new Map();

            /** @param {{ requestId: string; call: Omit<TauriTavernExtensionToolContext, 'signal' | 'attachImage'> & { arguments: Record<string, TauriTavernJsonValue> } }} event */
            async function executeCall({ requestId, call }) {
                const controller = new AbortController();
                pending.set(requestId, controller);
                try {
                    /** @type {Blob[]} */
                    const attached = [];
                    const value = await execute(call.arguments, {
                        runId: call.runId,
                        invocationId: call.invocationId,
                        callId: call.callId,
                        target: call.target,
                        signal: controller.signal,
                        attachImage: image => { attached.push(image); },
                    });
                    const images = await Promise.all(attached.map(async image => ({ data: encodeBytesToBase64(await image.arrayBuffer()) })));
                    if (!pending.has(requestId)) return;
                    await safeInvoke('resolve_agent_extension_tool_call', {
                        dto: { requestId, result: { kind: 'value', value: value === undefined ? null : value, images } },
                    });
                } catch (error) {
                    if (!pending.has(requestId)) return;
                    await safeInvoke('resolve_agent_extension_tool_call', {
                        dto: { requestId, result: { kind: 'error', message: extractErrorText(error) } },
                    });
                } finally {
                    pending.delete(requestId);
                }
            }

            const channel = channelFactory(event => {
                if (event.type === 'cancel') {
                    const controller = pending.get(event.requestId);
                    pending.delete(event.requestId);
                    controller?.abort();
                    return;
                }
                return executeCall(event).catch(error => {
                    console.error('[AgentTools] Failed to submit extension tool result', error);
                });
            });
            await safeInvoke('register_agent_extension_tool', { definition, channel });
        },
    };
}
