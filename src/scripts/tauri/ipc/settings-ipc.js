// @ts-check

import { getActiveHostContext } from '../../../tauri/main/context/runtime-context.js';
import { commandErrorResponse } from '../../util/command-error-utils.js';
import { hostInvalidate, hostInvalidateAll, hostInvoke } from '../host-invoke.js';

const PROVIDER_METADATA_SECRET_KEYS = new Set(['api_key_openrouter', 'api_key_nanogpt']);
const SECRET_BACKED_PROVIDER_METADATA_COMMANDS = Object.freeze([
    'get_openrouter_credits',
    'get_nanogpt_credits',
]);

const utf8Decoder = new TextDecoder('utf-8');

/**
 * @typedef {(command: string, args?: Record<string, any>, options?: Record<string, any>) => Promise<any>} SettingsInvokeFn
 * @typedef {{
 *   invoke?: SettingsInvokeFn | undefined;
 *   invalidate?: ((command: string, args?: Record<string, any>) => void) | undefined;
 *   invalidateAll?: ((command: string) => void) | undefined;
 * }} SettingsIpcDeps
 * @typedef {Error & {
 *   status: number;
 *   conflict?: boolean | undefined;
 *   currentRevision?: number | undefined;
 * }} SettingsIpcError
 */

/**
 * @param {SettingsIpcDeps} [deps]
 * @returns {{
 *   invoke: SettingsInvokeFn;
 *   invalidate: (command: string, args?: Record<string, any>) => void;
 *   invalidateAll: (command: string) => void;
 * }}
 */
function resolveSettingsDeps(deps = {}) {
    const activeContext = getActiveHostContext();
    return {
        invoke: deps.invoke ?? /** @type {SettingsInvokeFn | undefined} */ (activeContext?.safeInvoke) ?? hostInvoke,
        invalidate: deps.invalidate ?? /** @type {((command: string, args?: Record<string, any>) => void) | undefined} */ (activeContext?.invalidateInvoke) ?? hostInvalidate,
        invalidateAll: deps.invalidateAll ?? /** @type {((command: string) => void) | undefined} */ (activeContext?.invalidateInvokeAll) ?? hostInvalidateAll,
    };
}

/**
 * @param {string} message
 * @param {number} status
 * @param {{ cause?: unknown; conflict?: boolean | undefined; currentRevision?: number | undefined }} [details]
 * @returns {SettingsIpcError}
 */
function createSettingsIpcError(message, status, details = {}) {
    const error = /** @type {SettingsIpcError} */ (
        details.cause === undefined ? new Error(message) : new Error(message, { cause: details.cause })
    );
    error.status = status;
    if (details.conflict === true) {
        error.conflict = true;
    }
    if (details.currentRevision !== undefined) {
        error.currentRevision = details.currentRevision;
    }
    return error;
}

/**
 * @template T
 * @param {() => Promise<T>} run
 * @returns {Promise<T>}
 */
async function runWithCommandError(run) {
    try {
        return await run();
    } catch (error) {
        const resolved = commandErrorResponse(error);
        throw createSettingsIpcError(resolved.body, resolved.status, { cause: error });
    }
}

/**
 * @param {unknown} value
 * @returns {Record<string, any> | null}
 */
function asPlainObjectOrNull(value) {
    return value && typeof value === 'object' && !Array.isArray(value)
        ? /** @type {Record<string, any>} */ (value)
        : null;
}

/**
 * @param {unknown} value
 * @param {string} key
 * @returns {boolean}
 */
function hasOwn(value, key) {
    return Boolean(value && typeof value === 'object' && !Array.isArray(value)
        && Object.prototype.hasOwnProperty.call(value, key));
}

/**
 * Decodes a host byte payload (`ArrayBuffer` / `Uint8Array`), JSON string, or plain object to text.
 * @param {unknown} raw
 * @returns {string}
 */
function decodeTextPayload(raw) {
    if (raw instanceof ArrayBuffer) {
        return utf8Decoder.decode(new Uint8Array(raw));
    }
    if (ArrayBuffer.isView(raw)) {
        return utf8Decoder.decode(raw);
    }
    if (typeof raw === 'string') {
        return raw;
    }
    if (raw && typeof raw === 'object') {
        return JSON.stringify(raw);
    }
    return '';
}

/**
 * Decodes a host JSON byte payload (`ArrayBuffer` / `Uint8Array`), JSON string, or plain object.
 * @param {unknown} raw
 * @returns {Record<string, any>}
 */
function decodeJsonPayload(raw) {
    if (raw instanceof ArrayBuffer || ArrayBuffer.isView(raw) || typeof raw === 'string') {
        const text = decodeTextPayload(raw);
        if (!text) {
            return {};
        }
        const parsed = JSON.parse(text);
        return parsed && typeof parsed === 'object' ? parsed : {};
    }
    if (raw && typeof raw === 'object') {
        return /** @type {Record<string, any>} */ (raw);
    }
    return {};
}

/**
 * @param {{ invalidate: (command: string, args?: Record<string, any>) => void }} resolvedDeps
 */
function invalidateSecretState(resolvedDeps) {
    resolvedDeps.invalidate('secret_handle', { request: { action: 'read_state' } });
}

/**
 * @param {{ invalidateAll: (command: string) => void }} resolvedDeps
 * @param {unknown} key
 */
function invalidateSecretBackedProviderMetadata(resolvedDeps, key) {
    if (!PROVIDER_METADATA_SECRET_KEYS.has(String(key || ''))) {
        return;
    }
    for (const command of SECRET_BACKED_PROVIDER_METADATA_COMMANDS) {
        resolvedDeps.invalidateAll(command);
    }
}

/**
 * @param {{
 *   invalidate: (command: string, args?: Record<string, any>) => void;
 *   invalidateAll: (command: string) => void;
 * }} resolvedDeps
 * @param {unknown} key
 */
function notifySecretMutated(resolvedDeps, key) {
    invalidateSecretState(resolvedDeps);
    invalidateSecretBackedProviderMetadata(resolvedDeps, key);
}

/**
 * @param {unknown} params
 * @returns {{ ok: true; value: number | undefined } | { ok: false; error: string }}
 */
function parseExpectedPresetRevision(params) {
    const payload = asPlainObjectOrNull(params);
    if (!payload) {
        return { ok: true, value: undefined };
    }
    if (payload.force === true || payload.forceOverwrite === true) {
        return { ok: true, value: undefined };
    }
    const raw = hasOwn(payload, 'expectedRevision')
        ? payload.expectedRevision
        : (hasOwn(payload, 'expected_revision') ? payload.expected_revision : undefined);
    if (raw === undefined || raw === null) {
        return { ok: true, value: undefined };
    }
    if (typeof raw !== 'number' || !Number.isSafeInteger(raw) || raw < 0) {
        return { ok: false, error: 'Bad request: expectedRevision must be a non-negative integer' };
    }
    return { ok: true, value: raw };
}

/**
 * @param {unknown} error
 * @param {string} message
 * @returns {number | undefined}
 */
function extractCurrentRevision(error, message) {
    if (error && typeof error === 'object') {
        const direct = /** @type {Record<string, unknown>} */ (error).currentRevision;
        if (typeof direct === 'number' && Number.isSafeInteger(direct) && direct >= 0) {
            return direct;
        }
    }
    const match = /current revision (\d+)/i.exec(message);
    if (!match || !match[1]) {
        return undefined;
    }
    const parsed = Number(match[1]);
    return Number.isSafeInteger(parsed) && parsed >= 0 ? parsed : undefined;
}

/**
 * @param {unknown} value
 * @returns {string}
 */
function resolveQuickReplySetName(value) {
    if (typeof value === 'string') {
        return value.trim() ? value : '';
    }
    const payload = asPlainObjectOrNull(value);
    return typeof payload?.name === 'string' && payload.name.trim() ? payload.name : '';
}

/**
 * Reads the merged SillyTavern settings snapshot directly from `get_sillytavern_settings`.
 *
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<Record<string, any>>}
 */
export async function getSillyTavernSettingsSnapshot(deps = {}) {
    const { invoke } = resolveSettingsDeps(deps);
    const raw = await runWithCommandError(() => invoke('get_sillytavern_settings'));
    return decodeJsonPayload(raw);
}

/**
 * Creates a settings snapshot via `create_settings_snapshot`.
 *
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<{ result: 'ok' }>}
 */
export async function makeSettingsSnapshot(deps = {}) {
    const { invoke } = resolveSettingsDeps(deps);
    await runWithCommandError(() => invoke('create_settings_snapshot'));
    return { result: 'ok' };
}

/**
 * Lists available settings snapshots via `get_settings_snapshots`.
 *
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<Array<Record<string, any>>>}
 */
export async function getSettingsSnapshots(deps = {}) {
    const { invoke } = resolveSettingsDeps(deps);
    const snapshots = await runWithCommandError(() => invoke('get_settings_snapshots'));
    return Array.isArray(snapshots) ? snapshots : [];
}

/**
 * Loads the raw JSON text content of a settings snapshot via `load_settings_snapshot`.
 *
 * @param {string} name
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<string>}
 */
export async function loadSettingsSnapshot(name, deps = {}) {
    const { invoke } = resolveSettingsDeps(deps);
    const raw = await runWithCommandError(() => invoke('load_settings_snapshot', { name: name || '' }));
    return decodeTextPayload(raw);
}

/**
 * Restores a settings snapshot via `restore_settings_snapshot` and invalidates cached settings.
 *
 * @param {string} name
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<{ result: 'ok' }>}
 */
export async function restoreSettingsSnapshot(name, deps = {}) {
    const { invoke, invalidateAll } = resolveSettingsDeps(deps);
    await runWithCommandError(() => invoke('restore_settings_snapshot', { name: name || '' }));
    invalidateAll('get_sillytavern_settings');
    return { result: 'ok' };
}

/**
 * Reads secret exposure settings via `secret_handle` (`read_settings`).
 *
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<Record<string, any>>}
 */
export async function getSecretsSettings(deps = {}) {
    const { invoke } = resolveSettingsDeps(deps);
    return (await runWithCommandError(() => invoke('secret_handle', { request: { action: 'read_settings' } }))) || {};
}

/**
 * Finds a secret value by key and optional id via `secret_handle` (`find`).
 *
 * @param {{ key?: string | undefined; id?: string | null | undefined }} [params]
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<{ value: string }>}
 */
export async function findSecret({ key = '', id = null } = {}, deps = {}) {
    const { invoke } = resolveSettingsDeps(deps);
    const result = await runWithCommandError(() => invoke('secret_handle', {
        request: {
            action: 'find',
            dto: { key: key || '', id: id || null },
        },
    }));
    return result || { value: '' };
}

/**
 * Writes a secret value via `secret_handle` (`write`) and invalidates secret/provider credit caches.
 *
 * @param {{ key?: string | undefined; value?: string | undefined; label?: string | null | undefined }} [params]
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<{ id: string }>}
 */
export async function writeSecret({ key = '', value = '', label = null } = {}, deps = {}) {
    const resolvedDeps = resolveSettingsDeps(deps);
    const id = await runWithCommandError(() => resolvedDeps.invoke('secret_handle', {
        request: {
            action: 'write',
            dto: {
                key: key || '',
                value: value || '',
                label: label ?? null,
            },
        },
    }));
    notifySecretMutated(resolvedDeps, key);
    return { id };
}

/**
 * Deletes a secret value via `secret_handle` (`delete`) and invalidates secret/provider credit caches.
 *
 * @param {{ key?: string | undefined; id?: string | null | undefined }} [params]
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function deleteSecret({ key = '', id = null } = {}, deps = {}) {
    const resolvedDeps = resolveSettingsDeps(deps);
    await runWithCommandError(() => resolvedDeps.invoke('secret_handle', {
        request: {
            action: 'delete',
            dto: {
                key: key || '',
                id: id || null,
            },
        },
    }));
    notifySecretMutated(resolvedDeps, key);
    return { ok: true };
}

/**
 * Rotates the active secret for a key via `secret_handle` (`rotate`) and invalidates secret/provider credit caches.
 *
 * @param {{ key?: string | undefined; id?: string | undefined }} [params]
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function rotateSecret({ key = '', id = '' } = {}, deps = {}) {
    const resolvedDeps = resolveSettingsDeps(deps);
    await runWithCommandError(() => resolvedDeps.invoke('secret_handle', {
        request: {
            action: 'rotate',
            dto: {
                key: key || '',
                id: id || '',
            },
        },
    }));
    notifySecretMutated(resolvedDeps, key);
    return { ok: true };
}

/**
 * Renames a secret label via `secret_handle` (`rename`) and invalidates cached secret state.
 *
 * @param {{ key?: string | undefined; id?: string | undefined; label?: string | undefined }} [params]
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function renameSecret({ key = '', id = '', label = '' } = {}, deps = {}) {
    const resolvedDeps = resolveSettingsDeps(deps);
    await runWithCommandError(() => resolvedDeps.invoke('secret_handle', {
        request: {
            action: 'rename',
            dto: {
                key: key || '',
                id: id || '',
                label: label || '',
            },
        },
    }));
    invalidateSecretState(resolvedDeps);
    return { ok: true };
}

/**
 * Reads masked secret metadata state via `secret_handle` (`read_state`).
 * Throws a status 503 error (`secret_state_unavailable`) when the host call fails.
 *
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<Record<string, any>>}
 */
export async function readSecretsState(deps = {}) {
    const { invoke } = resolveSettingsDeps(deps);
    try {
        return (await invoke('secret_handle', { request: { action: 'read_state' } })) || {};
    } catch (error) {
        console.warn('Failed to read secret state:', error);
        throw createSettingsIpcError('secret_state_unavailable', 503, { cause: error });
    }
}

/**
 * Reads all exposed active secret values via `secret_handle` (`view`).
 * Throws a status 403 error (`Forbidden`) when key exposure is disabled or denied.
 *
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<Record<string, any>>}
 */
export async function viewSecrets(deps = {}) {
    const { invoke } = resolveSettingsDeps(deps);
    try {
        return (await invoke('secret_handle', { request: { action: 'view' } })) || {};
    } catch (error) {
        throw createSettingsIpcError('Forbidden', 403, { cause: error });
    }
}

/**
 * @param {string} apiId
 * @param {string} name
 * @returns {Promise<number | null>} Null means the preset does not exist.
 */
export async function readStoredPresetRevision(apiId, name) {
    const { invoke } = resolveSettingsDeps();
    const revision = await runWithCommandError(() => invoke('get_preset_revision', { apiId, name }));
    if (revision !== null && (!Number.isSafeInteger(revision) || revision < 0)) {
        throw new Error('Invalid preset revision');
    }
    return revision;
}

/**
 * Saves a preset with optional optimistic-locking revision checks via `save_preset`.
 * Invalidates cached settings on success and on 409 conflict.
 *
 * @param {{
 *   name?: string | undefined;
 *   apiId?: string | undefined;
 *   preset?: unknown;
 *   expectedRevision?: unknown;
 *   expected_revision?: unknown;
 *   force?: boolean | undefined;
 *   forceOverwrite?: boolean | undefined;
 * }} [params]
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<{ name: string; revision?: number; [key: string]: any }>}
 */
export async function savePreset(params = {}, deps = {}) {
    const expectedRevision = parseExpectedPresetRevision(params);
    if (!expectedRevision.ok) {
        throw createSettingsIpcError(expectedRevision.error, 400);
    }

    const { invoke, invalidateAll } = resolveSettingsDeps(deps);
    const fallbackName = params?.name || '';
    const dto = {
        name: fallbackName,
        apiId: params?.apiId || '',
        preset_json: JSON.stringify(params?.preset ?? null),
        ...(expectedRevision.value !== undefined ? { expected_revision: expectedRevision.value } : {}),
    };

    try {
        const result = await invoke('save_preset', { dto });
        invalidateAll('get_sillytavern_settings');
        return result && typeof result === 'object' && !Array.isArray(result)
            ? { ...result, name: typeof result.name === 'string' && result.name ? result.name : fallbackName }
            : { name: fallbackName };
    } catch (error) {
        const resolved = commandErrorResponse(error);
        if (resolved.status === 409) {
            invalidateAll('get_sillytavern_settings');
            const currentRevision = extractCurrentRevision(error, resolved.body);
            throw createSettingsIpcError(resolved.body, 409, {
                cause: error,
                conflict: true,
                currentRevision,
            });
        }
        throw createSettingsIpcError(resolved.body, resolved.status, { cause: error });
    }
}

/**
 * Deletes a preset via `delete_preset` and invalidates cached settings.
 *
 * @param {{ name?: string | undefined; apiId?: string | undefined }} [params]
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function deletePreset({ name = '', apiId = '' } = {}, deps = {}) {
    const { invoke, invalidateAll } = resolveSettingsDeps(deps);
    await runWithCommandError(() => invoke('delete_preset', {
        dto: {
            name: name || '',
            apiId: apiId || '',
        },
    }));
    invalidateAll('get_sillytavern_settings');
    return { ok: true };
}

/**
 * Restores a default preset via `restore_preset` and invalidates cached settings.
 *
 * @param {{ name?: string | undefined; apiId?: string | undefined }} [params]
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<{ isDefault: boolean; preset: Record<string, any> }>}
 */
export async function restorePreset({ name = '', apiId = '' } = {}, deps = {}) {
    const { invoke, invalidateAll } = resolveSettingsDeps(deps);
    const result = await runWithCommandError(() => invoke('restore_preset', {
        dto: {
            name: name || '',
            apiId: apiId || '',
        },
    }));
    invalidateAll('get_sillytavern_settings');
    return result || { isDefault: false, preset: {} };
}

/**
 * Saves a Quick Reply set via `save_quick_reply_set` and invalidates cached settings.
 *
 * @param {Record<string, any>} quickReplySet
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function saveQuickReplySet(quickReplySet, deps = {}) {
    if (!resolveQuickReplySetName(quickReplySet)) {
        throw createSettingsIpcError('Quick Reply set name is required', 400);
    }
    const { invoke, invalidateAll } = resolveSettingsDeps(deps);
    await runWithCommandError(() => invoke('save_quick_reply_set', { json: JSON.stringify(quickReplySet) }));
    invalidateAll('get_sillytavern_settings');
    return { ok: true };
}

/**
 * Deletes a Quick Reply set by name (or set object) via `delete_quick_reply_set` and invalidates cached settings.
 *
 * @param {string | { name?: string | undefined }} nameOrSet
 * @param {SettingsIpcDeps} [deps]
 * @returns {Promise<{ ok: true }>}
 */
export async function deleteQuickReplySet(nameOrSet, deps = {}) {
    const name = resolveQuickReplySetName(nameOrSet);
    if (!name) {
        throw createSettingsIpcError('Quick Reply set name is required', 400);
    }
    const { invoke, invalidateAll } = resolveSettingsDeps(deps);
    await runWithCommandError(() => invoke('delete_quick_reply_set', { name }));
    invalidateAll('get_sillytavern_settings');
    return { ok: true };
}
