// @ts-check

import { getSillyTavernLocale } from '../../../tauri/main/adapters/st/sillytavern-i18n.js';
import { hostInvoke } from '../host-invoke.js';

/** @typedef {{ extensionName: string, global: boolean }} ExtensionRef */

/** @param {string} command @param {Record<string, unknown>} args */
function invoke(command, args) {
    return hostInvoke(command, { ...args, locale: getSillyTavernLocale() });
}

/** @param {{ url: string, global: boolean, branch?: string }} options */
export async function installExtension({ url, global, branch }) {
    const result = await invoke('install_extension', { url, global, branch: branch?.trim() || null });
    return {
        display_name: result.display_name,
        author: result.author,
        version: result.version,
        extensionPath: result.extension_path,
        folderName: result.folder_name,
    };
}

/** @param {ExtensionRef} ref */
export async function updateExtension(ref) {
    const result = await invoke('update_extension', ref);
    return { isUpToDate: result.is_up_to_date, shortCommitHash: result.short_commit_hash };
}

/** @param {ExtensionRef} ref */
export function deleteExtension(ref) {
    return invoke('delete_extension', ref);
}

/** @param {ExtensionRef} ref @param {AbortSignal} [signal] */
export async function getExtensionVersion(ref, signal) {
    if (signal?.aborted) return null;

    // Cancelling the dialog stops waiting, not the native Git operation.
    let onAbort = () => {};
    try {
        const request = invoke('get_extension_version', ref);
        const result = signal ? await Promise.race([request, new Promise(resolve => {
            onAbort = () => resolve(null);
            signal.addEventListener('abort', onAbort, { once: true });
        })]) : await request;
        if (signal?.aborted) return null;
        return {
            currentBranchName: result.current_branch_name,
            currentCommitHash: result.current_commit_hash,
            isUpToDate: result.is_up_to_date,
            remoteUrl: result.remote_url,
        };
    } catch (error) {
        if (signal?.aborted) return null;
        throw error;
    } finally {
        signal?.removeEventListener('abort', onAbort);
    }
}

/** @param {ExtensionRef} ref */
export function getExtensionBranches(ref) {
    return invoke('get_extension_branches', ref);
}

/** @param {ExtensionRef & { branch: string }} options */
export function switchExtensionBranch(options) {
    return invoke('switch_extension_branch', options);
}

/** @param {{ extensionName: string, source: string, destination: string }} options */
export function moveExtension(options) {
    return invoke('move_extension', options);
}
