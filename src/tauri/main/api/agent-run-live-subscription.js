// @ts-check

import { createChannel } from '../../../tauri-bridge.js';
import { reportAsyncError, requireRunId } from './api-helpers.js';

/**
 * Each subscription opens its own host live projection handle and streams it over its own Channel. The handle is
 * closed once, when the subscriber unsubscribes or the stream ends; closing it ends the stream. The Channel is created
 * only for the stream call: the host ends every Channel it receives, which unregisters its callback.
 * @param {{
 *   safeInvoke: import('../context/types.js').TauriMainContext['safeInvoke'];
 *   channelFactory?: (onmessage: (update: TauriTavernAgentRunLiveUpdate) => void) => unknown;
 * }} deps
 * @returns {TauriTavernAgentApi['subscribeLiveProjection']}
 */
export function createAgentRunLiveSubscribe({ safeInvoke, channelFactory = createChannel }) {
    /**
     * @param {string} runId
     * @param {(update: TauriTavernAgentRunLiveUpdate) => void} handler
     * @param {{ onError?: ((error: unknown) => void) | undefined }} [options]
     */
    return function subscribeLiveProjection(runId, handler, options = {}) {
        const normalizedRunId = requireRunId(runId);
        if (typeof handler !== 'function') {
            throw new Error('handler is required');
        }
        const onError = options?.onError;

        let active = true;
        /** @type {number | null} */
        let rid = null;
        /** @type {Promise<void> | null} */
        let closing = null;
        /** @param {TauriTavernAgentRunLiveUpdate} update */
        const deliver = (update) => {
            if (!active) {
                return;
            }
            try {
                handler(update);
            } catch (error) {
                reportError(error, onError);
            }
        };
        const close = () => {
            closing ??= Promise.resolve(safeInvoke('plugin:resources|close', { rid }))
                .then(() => undefined, error => reportError(error, onError));
            return closing;
        };

        void (async () => {
            try {
                rid = await safeInvoke('open_agent_run_live_projection', { dto: { runId: normalizedRunId } });
                if (active) {
                    await safeInvoke('stream_agent_run_live_projection', { rid, channel: channelFactory(deliver) });
                }
            } catch (error) {
                if (active) {
                    reportError(error, onError);
                }
            } finally {
                active = false;
                if (rid != null) {
                    await close();
                }
            }
        })();

        return function unsubscribe() {
            active = false;
            if (rid != null) {
                void close();
            }
        };
    };
}

/**
 * @param {unknown} error
 * @param {((error: unknown) => void) | undefined} onError
 */
function reportError(error, onError) {
    if (typeof onError === 'function') {
        try {
            onError(error);
            return;
        } catch (callbackError) {
            error = callbackError;
        }
    }
    reportAsyncError(error);
}
