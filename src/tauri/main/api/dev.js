// @ts-check

import { createBackendLogBridge } from '../services/dev-logging/backend-log-bridge.js';
import { buildCompilePreviewDto } from '../services/dev-logging/compile-preview-context.js';
import {
    getFrontendLogEntries,
    isFrontendConsoleCaptureEnabled,
    setFrontendConsoleCaptureEnabled,
    subscribeFrontendLogs,
} from '../services/dev-logging/frontend-log-capture.js';
import {
    createLlmApiLogBridge,
    requirePositiveInteger,
} from '../services/dev-logging/llm-api-log-bridge.js';

/**
 * @template T
 * @param {T[]} entries
 * @param {{ limit?: number }} options
 */
function sliceTail(entries, options = {}) {
    if (options.limit === undefined) {
        return entries.slice();
    }

    const limit = requirePositiveInteger(options.limit, 'limit');
    return entries.slice(-limit);
}

/**
 * @typedef {{
 *   frontend_console_capture: boolean;
 *   llm_api_keep: number;
 * }} DevLoggingSettings
 * @typedef {{
 *   frontend_console_capture?: boolean;
 *   llm_api_keep?: number;
 * }} DevLoggingSettingsPatch
 */

/**
 * @param {Pick<import('../context/types.js').TauriMainContext, 'safeInvoke'>} deps
 */
function createDevSettingsStore({ safeInvoke }) {
    return {
        /** @returns {Promise<DevLoggingSettings>} */
        async read() {
            const settings = await safeInvoke('get_tauritavern_settings');
            return settings.dev;
        },
        /**
         * @param {DevLoggingSettingsPatch} patch
         * @returns {Promise<DevLoggingSettings>}
         */
        async update(patch) {
            const settings = await safeInvoke('update_tauritavern_settings', {
                dto: {
                    dev: patch,
                },
            });
            return settings.dev;
        },
    };
}

/**
 * @param {{ settings: ReturnType<typeof createDevSettingsStore> }} deps
 */
function createFrontendLogsApi({ settings }) {
    return {
        /** @param {{ limit?: number }} [options] */
        async list(options = {}) {
            return sliceTail(getFrontendLogEntries(), options);
        },
        /**
         * @param {(entry: TauriTavernFrontendLogEntry) => void} handler
         * @returns {Promise<TauriTavernHostUnsubscribe>}
         */
        async subscribe(handler) {
            if (typeof handler !== 'function') {
                throw new Error('handler must be a function');
            }

            const unsubscribe = subscribeFrontendLogs(handler);
            return () => {
                unsubscribe();
            };
        },
        async getConsoleCaptureEnabled() {
            const { frontend_console_capture: enabled } = await settings.read();
            if (enabled !== isFrontendConsoleCaptureEnabled()) {
                setFrontendConsoleCaptureEnabled(enabled);
            }
            return enabled;
        },
        /** @param {boolean} enabled */
        async setConsoleCaptureEnabled(enabled) {
            const nextEnabled = Boolean(enabled);
            await settings.update({
                frontend_console_capture: nextEnabled,
            });
            setFrontendConsoleCaptureEnabled(nextEnabled);
        },
    };
}

/**
 * @param {Pick<import('../context/types.js').TauriMainContext, 'safeInvoke'>} deps
 */
function createDevApi({ safeInvoke }) {
    const settings = createDevSettingsStore({ safeInvoke });
    const frontendLogs = createFrontendLogsApi({ settings });
    const backendLogs = createBackendLogBridge({ safeInvoke });
    const llmApiLogsBridge = createLlmApiLogBridge({ safeInvoke });

    return {
        frontendLogs,
        backendLogs,
        async exportBundle() {
            const result = await safeInvoke('devlog_handle', {
                request: {
                    action: 'export_bundle',
                    frontendEntries: getFrontendLogEntries(),
                },
            });
            return result.delivered;
        },
        llmApiLogs: {
            ...llmApiLogsBridge,
            async getKeep() {
                const { llm_api_keep: keep } = await settings.read();
                return keep;
            },
            /** @param {number} value */
            async setKeep(value) {
                await settings.update({
                    llm_api_keep: requirePositiveInteger(value, 'value'),
                });
            },
        },
        requestInspector: {
            /**
             * @param {number} id
             */
            async getLogView(id) {
                return safeInvoke('devlog_handle', {
                    request: {
                        action: 'get_llm_api_log_view',
                        id: requirePositiveInteger(id, 'id'),
                    },
                });
            },
            /**
             * Compiles the next request strictly in read-only preview mode via Rust
             * `ContextCompilerService`, returning wire preview + native `PromptProvenance`.
             * @param {Record<string, unknown>} [options]
             */
            async preview(options = {}) {
                const dto = await buildCompilePreviewDto(options);
                return safeInvoke('compile_chat_context_preview', { dto });
            },
        },
    };
}

/**
 * @param {TauriTavernHostApi} api
 * @param {import('../context/types.js').TauriMainContext} context
 */
export function installDevApi(api, context) {
    api.dev = createDevApi(context);
}
