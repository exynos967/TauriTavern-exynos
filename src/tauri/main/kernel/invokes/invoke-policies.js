// @ts-check

import { fnv1a32 } from '../hash-utils.js';

const PROVIDER_METADATA_TIMEOUT_MS = 35_000;

/** @type {ReadonlySet<string>} */
const SETTINGS_WRITE_COMMANDS = new Set([
    'commit_settings_sections',
    'restore_settings_snapshot',
    'save_preset',
    'delete_preset',
    'restore_preset',
    'save_theme',
    'delete_theme',
    'save_quick_reply_set',
    'delete_quick_reply_set',
    'delete_world_info',
    'import_world_info',
    'adopt_character_lorebook',
    'resolve_character_lorebook_adoption',
    'import_character',
    'upload_avatar',
    'update_avatar',
    'delete_avatar',
]);

/** @type {ReadonlySet<string>} */
const EXTENSION_WRITE_COMMANDS = new Set([
    'install_extension',
    'delete_extension',
    'move_extension',
    'update_extension',
    'switch_extension_branch',
]);

/** @type {ReadonlySet<string>} */
const PERSONAS_WRITE_COMMANDS = new Set([
    'commit_settings_sections',
]);

/** @type {ReadonlySet<string>} */
const CHAT_WRITE_COMMANDS = new Set([
    'append_chat_message',
    'update_chat_message',
    'delete_chat_messages',
    'switch_chat_swipe',
    'update_chat_metadata',
]);

/** @type {readonly TauriInvokeCommand[]} */
const CHAT_SUMMARY_COMMANDS = Object.freeze([
    'list_recent_chat_summaries',
    'list_recent_group_chat_summaries',
    'get_character_chats_by_id',
]);

/** @type {ReadonlySet<string>} */
const TAURITAVERN_SETTINGS_WRITE_COMMANDS = new Set([
    'update_tauritavern_settings',
    'set_keys_exposure',
    'set_request_proxy',
]);

/** @type {ReadonlySet<string>} */
const SECRET_WRITE_ACTIONS = new Set(['write', 'delete', 'rotate', 'rename']);

/** @type {ReadonlySet<string>} */
const TAVERN_HELPER_SETTINGS_INVALIDATION_ACTIONS = new Set([
    'create_worldbook',
    'create_or_replace_worldbook',
    'delete_worldbook',
    'get_or_create_chat_worldbook',
    'rebind_global_worldbooks',
    'replace_preset',
]);

/** @type {ReadonlySet<string>} */
const PROVIDER_CREDITS_SECRET_KEYS = new Set(['api_key_openrouter', 'api_key_nanogpt']);

/** @type {ReadonlySet<string>} */
const SYNC_READ_ONLY_ACTIONS = new Set([
    'get_dataset_catalog',
    'lan_get_status',
    'lan_get_pairing_info',
    'lan_discover_devices',
    'lan_list_devices',
    'automation_get_config',
    'automation_get_status',
    'tt_list_servers',
]);

/** @type {ReadonlySet<string>} */
const SYNC_DATA_IMPORT_ACTIONS = new Set(['lan_sync_from_device', 'tt_pull']);

/** @type {readonly TauriInvokeCommand[]} */
export const FULL_DATA_IMPORT_INVALIDATIONS = Object.freeze([
    'get_sillytavern_settings',
    'get_personas',
    'secret_handle',
    'get_extensions',
    'get_tauritavern_settings',
    'get_openrouter_credits',
    'get_nanogpt_credits',
    ...CHAT_SUMMARY_COMMANDS,
]);

/** @type {readonly TauriInvokeCommand[]} */
const SETTINGS_SYNC_COMMANDS = Object.freeze([
    'get_sillytavern_settings',
    'get_personas',
    'get_tauritavern_settings',
]);

/** @type {readonly TauriInvokeCommand[]} */
const CHARACTERS_SYNC_COMMANDS = Object.freeze([
    'get_sillytavern_settings',
    'get_character_chats_by_id',
]);

/** @type {readonly TauriInvokeCommand[]} */
const SECRETS_SYNC_COMMANDS = Object.freeze([
    'secret_handle',
    'get_openrouter_credits',
    'get_nanogpt_credits',
]);

/** @type {readonly TauriInvokeCommand[]} */
const EXTENSIONS_SYNC_COMMANDS = Object.freeze([
    'get_extensions',
    'get_sillytavern_settings',
]);

/** @type {Readonly<Record<string, readonly TauriInvokeCommand[]>>} */
const SYNC_APPLIED_SCOPE_INVALIDATIONS = Object.freeze({
    settings: SETTINGS_SYNC_COMMANDS,
    presets: SETTINGS_SYNC_COMMANDS,
    world_info: SETTINGS_SYNC_COMMANDS,
    chats: CHAT_SUMMARY_COMMANDS,
    characters: CHARACTERS_SYNC_COMMANDS,
    secrets: SECRETS_SYNC_COMMANDS,
    extensions: EXTENSIONS_SYNC_COMMANDS,
    mcp: EXTENSIONS_SYNC_COMMANDS,
});

/** @type {ReadonlySet<string>} */
export const SYNC_APPLIED_KNOWN_SCOPES = new Set(Object.keys(SYNC_APPLIED_SCOPE_INVALIDATIONS));

/**
 * Resolve all cached read commands that must be invalidated when the Rust host emits `sync:applied`.
 * Fails safe to `FULL_DATA_IMPORT_INVALIDATIONS` when scope metadata is missing, empty, or unknown.
 *
 * @param {{ allDatasets?: boolean | undefined; scopes?: readonly unknown[] | undefined } | null | undefined} payload
 * @returns {readonly TauriInvokeCommand[]}
 */
export function resolveSyncAppliedInvalidatedCommands(payload) {
    if (!payload || typeof payload !== 'object' || Array.isArray(payload)) {
        return FULL_DATA_IMPORT_INVALIDATIONS;
    }

    if (payload.allDatasets || !Array.isArray(payload.scopes) || payload.scopes.length === 0) {
        return FULL_DATA_IMPORT_INVALIDATIONS;
    }

    /** @type {Set<TauriInvokeCommand>} */
    const targets = new Set();

    for (const rawScope of payload.scopes) {
        const scope = typeof rawScope === 'string' ? rawScope.trim() : '';
        const scopeCommands = scope && Object.prototype.hasOwnProperty.call(SYNC_APPLIED_SCOPE_INVALIDATIONS, scope)
            ? SYNC_APPLIED_SCOPE_INVALIDATIONS[scope]
            : undefined;
        if (!scopeCommands) {
            return FULL_DATA_IMPORT_INVALIDATIONS;
        }
        for (const command of scopeCommands) {
            targets.add(command);
        }
    }

    return Array.from(targets);
}

/** @type {readonly TauriInvokeCommand[]} */
const PROVIDER_CREDITS_COMMANDS = Object.freeze([
    'get_openrouter_credits',
    'get_nanogpt_credits',
]);

/**
 * Resolve all cached read commands that must be invalidated after a write command executes.
 * Kept alongside `createHostInvokePolicies` as a single source of truth for TTL cache invalidation.
 *
 * @param {TauriInvokeCommand | string} command
 * @param {any} [args]
 * @returns {readonly TauriInvokeCommand[]}
 */
export function getInvalidatedCacheCommands(command, args) {
    const normalized = String(command || '').trim();
    if (!normalized) {
        return [];
    }

    if (normalized === 'import_data_archive_from_picker') {
        return FULL_DATA_IMPORT_INVALIDATIONS;
    }

    if (normalized === 'sync_handle') {
        const action = typeof args?.request?.action === 'string' ? args.request.action.trim() : '';
        if (action && SYNC_READ_ONLY_ACTIONS.has(action)) {
            return [];
        }
        if (!action || SYNC_DATA_IMPORT_ACTIONS.has(action)) {
            return FULL_DATA_IMPORT_INVALIDATIONS;
        }
        return ['get_sillytavern_settings', 'get_tauritavern_settings'];
    }

    /** @type {TauriInvokeCommand[]} */
    const targets = [];

    if (normalized === 'finish_chunked_commit') {
        const domain = typeof args?.request?.domain === 'string' ? args.request.domain.trim() : '';
        if (domain === 'settings') {
            targets.push('get_sillytavern_settings', 'get_personas');
        } else if (domain === 'world_info') {
            targets.push('get_sillytavern_settings');
        } else if (domain === 'chat') {
            targets.push(...CHAT_SUMMARY_COMMANDS);
        }
    }

    if (SETTINGS_WRITE_COMMANDS.has(normalized)) {
        targets.push('get_sillytavern_settings');
    }

    if (EXTENSION_WRITE_COMMANDS.has(normalized)) {
        targets.push('get_extensions');
    }

    if (PERSONAS_WRITE_COMMANDS.has(normalized)) {
        targets.push('get_personas');
    }

    if (CHAT_WRITE_COMMANDS.has(normalized)) {
        targets.push(...CHAT_SUMMARY_COMMANDS);
    }

    if (normalized === 'chat_state_handle') {
        const action = typeof args?.request?.action === 'string' ? args.request.action.trim() : '';
        if (action === 'set_global_variables' || action === 'patch_global_variables') {
            targets.push('get_sillytavern_settings');
        }
    }

    if (normalized === 'tavern_helper_handle') {
        const action = typeof args?.request?.action === 'string' ? args.request.action.trim() : '';
        if (TAVERN_HELPER_SETTINGS_INVALIDATION_ACTIONS.has(action)) {
            targets.push('get_sillytavern_settings');
        }
    }

    if (TAURITAVERN_SETTINGS_WRITE_COMMANDS.has(normalized)) {
        targets.push('get_tauritavern_settings');
    }

    if (normalized === 'set_keys_exposure') {
        targets.push('secret_handle');
    }

    if (normalized === 'set_request_proxy') {
        targets.push(...PROVIDER_CREDITS_COMMANDS);
    }

    if (normalized === 'secret_handle') {
        const action = typeof args?.request?.action === 'string' ? args.request.action.trim() : '';
        if (SECRET_WRITE_ACTIONS.has(action)) {
            targets.push('secret_handle');
            const key = typeof args?.request?.dto?.key === 'string' ? args.request.dto.key.trim() : '';
            if (action !== 'rename' && PROVIDER_CREDITS_SECRET_KEYS.has(key)) {
                targets.push(...PROVIDER_CREDITS_COMMANDS);
            }
        }
    }

    return targets;
}

/**
 * @typedef {import('./tauri-commands.js').TauriInvokeCommand} TauriInvokeCommand
 *
 * @typedef {(
 *   command: TauriInvokeCommand | string,
 *   args?: any,
 * ) => Promise<any>} InvokeTransport
 *
 * @typedef {{
 *   kind: 'dedupe';
 *   key?: ((args: any) => string | null | undefined) | undefined;
 *   cacheTtlMs?: number | undefined;
 *   cacheLimit?: number | undefined;
 *   maxConcurrent?: number | undefined;
 *   timeoutMs?: number | undefined;
 * }} DedupePolicy
 *
 * @typedef {DedupePolicy} InvokePolicy
 * @typedef {Partial<Record<TauriInvokeCommand, InvokePolicy>> & Record<string, InvokePolicy>} HostInvokePolicies
 */

/** @param {any} args */
function exactTokenizerRequestKey(args) {
    const dto = args?.dto ?? args ?? {};
    return JSON.stringify(dto);
}

/**
 * @param {any} args
 * @returns {string}
 */
function providerMetadataKey(args) {
    const dto = args?.dto ?? args ?? {};
    const json = JSON.stringify(dto);
    return fnv1a32(json);
}

/**
 * Centralized invoke policies for the host kernel.
 *
 * Keep this module free of higher-level imports (services/routes/adapters).
 *
 * @returns {HostInvokePolicies}
 */
export function createHostInvokePolicies() {
    return {
        get_bootstrap_metadata: {
            kind: 'dedupe',
            key: () => 'singleton',
        },
        get_sillytavern_settings: {
            kind: 'dedupe',
            key: () => 'singleton',
            cacheTtlMs: 15_000,
            cacheLimit: 1,
        },
        secret_handle: {
            kind: 'dedupe',
            key: (args) => args?.request?.action === 'read_state' ? 'read_state' : null,
            cacheTtlMs: 5_000,
            cacheLimit: 1,
        },
        get_extensions: {
            kind: 'dedupe',
            key: () => 'singleton',
            cacheTtlMs: 5_000,
            cacheLimit: 1,
        },
        get_client_version: {
            kind: 'dedupe',
            key: () => 'singleton',
            cacheTtlMs: 5_000,
            cacheLimit: 1,
        },
        get_tauritavern_settings: {
            kind: 'dedupe',
            key: () => 'singleton',
            cacheTtlMs: 5_000,
            cacheLimit: 1,
        },
        count_openai_token_prefixes: {
            kind: 'dedupe',
            maxConcurrent: 1,
            key: exactTokenizerRequestKey,
        },
        get_openrouter_providers: {
            kind: 'dedupe',
            key: () => 'singleton',
            timeoutMs: PROVIDER_METADATA_TIMEOUT_MS,
            cacheTtlMs: 60_000,
            cacheLimit: 1,
        },
        get_openrouter_model_providers: {
            kind: 'dedupe',
            maxConcurrent: 2,
            timeoutMs: PROVIDER_METADATA_TIMEOUT_MS,
            cacheTtlMs: 60_000,
            cacheLimit: 50,
            key: providerMetadataKey,
        },
        get_nanogpt_model_providers: {
            kind: 'dedupe',
            maxConcurrent: 2,
            timeoutMs: PROVIDER_METADATA_TIMEOUT_MS,
            cacheTtlMs: 60_000,
            cacheLimit: 50,
            key: providerMetadataKey,
        },
        get_openrouter_credits: {
            kind: 'dedupe',
            key: () => 'singleton',
            timeoutMs: PROVIDER_METADATA_TIMEOUT_MS,
            cacheTtlMs: 30_000,
            cacheLimit: 1,
        },
        get_nanogpt_credits: {
            kind: 'dedupe',
            key: () => 'singleton',
            timeoutMs: PROVIDER_METADATA_TIMEOUT_MS,
            cacheTtlMs: 30_000,
            cacheLimit: 1,
        },
    };
}
