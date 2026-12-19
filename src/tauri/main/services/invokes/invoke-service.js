// @ts-check

import { extractErrorText } from '../../../../scripts/util/command-error-utils.js';
import { withTauriArgumentAliases } from '../../../../tauri-bridge.js';
import { createInvokeBroker } from '../../brokers/invoke-broker.js';
import { findUpstreamFailureDetails } from '../../kernel/upstream-failure.js';

/**
 * @typedef {import('../../context/types.js').TauriInvokeFn} TauriInvokeFn
 * @typedef {import('../../context/types.js').TauriInvokeCommand} TauriInvokeCommand
 */

/**
 * @param {{
 *   invoke: TauriInvokeFn;
 *   policies: Record<string, any>;
 * }} deps
 */
export function createInvokeService({ invoke, policies }) {
    const settingsWriters = new Set([
        'finish_settings_commit', 'restore_settings_snapshot', 'save_preset', 'delete_preset',
        'restore_preset', 'save_theme', 'delete_theme', 'save_quick_reply_set',
        'delete_quick_reply_set', 'finish_world_info_commit', 'delete_world_info',
        'import_world_info', 'adopt_character_lorebook', 'resolve_character_lorebook_adoption',
        'import_character', 'upload_avatar', 'update_avatar', 'delete_avatar',
        'import_data_archive_from_picker', 'sync_handle',
    ]);
    const extensionWriters = new Set([
        'install_extension', 'delete_extension', 'move_extension', 'update_extension',
        'switch_extension_branch', 'import_data_archive_from_picker',
    ]);
    /**
     * @param {TauriInvokeCommand} command
     * @param {any} args
     * @param {{ headers?: HeadersInit }} [options]
     */
    async function invokeTransport(command, args = {}, options) {
        const invokeArgs = withTauriArgumentAliases(args);

        try {
            return await invoke(command, invokeArgs, options);
        } catch (error) {
            const raised = new Error(extractErrorText(error) || `Command failed: ${command}`, { cause: error });
            const details = findUpstreamFailureDetails(error);
            if (details) {
                // @ts-ignore - structured backend error details.
                raised.details = details;
            }
            throw raised;
        } finally {
            if (settingsWriters.has(command)) {
                invokeBroker.invalidateAll('get_sillytavern_settings');
            }
            const action = args?.request?.action;
            if ((command === 'secret_handle' && ['write', 'delete', 'rotate', 'rename'].includes(action))
                || String(command) === 'set_keys_exposure' || command === 'import_data_archive_from_picker') {
                invokeBroker.invalidateAll('secret_handle');
            }
            if (extensionWriters.has(command)) {
                invokeBroker.invalidateAll('get_extensions');
            }
            if (command === 'update_tauritavern_settings') {
                invokeBroker.invalidateAll('get_tauritavern_settings');
            }
        }
    }

    let invokeTransportRef = invokeTransport;

    /** @param {string} command @param {any} args */
    const transport = (command, args) => invokeTransportRef(/** @type {TauriInvokeCommand} */ (command), args);

    const invokeBroker = createInvokeBroker({
        transport,
        policies,
    });

    /**
     * @param {TauriInvokeCommand} command
     * @param {any} args
     */
    async function safeInvoke(command, args = {}) {
        return invokeBroker.invoke(command, args);
    }

    /**
     * @param {TauriInvokeCommand} command
     * @param {any} args
     */
    function invalidateInvoke(command, args = {}) {
        invokeBroker.invalidate(command, args);
    }

    /** @param {TauriInvokeCommand} command */
    function invalidateInvokeAll(command) {
        invokeBroker.invalidateAll(command);
    }

    /** @param {TauriInvokeCommand} command */
    function flushInvokes(command) {
        return invokeBroker.flush(command);
    }

    function flushAllInvokes() {
        return invokeBroker.flushAll();
    }

    return {
        safeInvoke,
        invalidateInvoke,
        invalidateInvokeAll,
        flushInvokes,
        flushAllInvokes,
        get invokeTransport() {
            return invokeTransportRef;
        },
        set invokeTransport(next) {
            invokeTransportRef = next;
        },
        invokeBroker,
    };
}
