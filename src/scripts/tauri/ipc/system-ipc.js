// @ts-check

import { getActiveHostContext } from '../../../tauri/main/context/runtime-context.js';
import { createCharacterService } from '../../../tauri/main/services/characters/character-service.js';
import { getHostInvokeBroker, hostInvoke } from '../host-invoke.js';

/**
 * @typedef {(command: string, args?: Record<string, any>, options?: Record<string, any>) => Promise<any>} SystemInvokeFn
 * @typedef {{
 *   prime?: ((command: string, args: any, value: any) => void) | undefined;
 * }} SystemInvokeBroker
 * @typedef {{
 *   invoke?: SystemInvokeFn | undefined;
 *   broker?: SystemInvokeBroker | null | undefined;
 *   normalizeCharacter?: ((character: any) => any) | undefined;
 * }} SystemIpcDeps
 */

/**
 * Loads startup bootstrap metadata via `get_bootstrap_metadata`, primes the
 * host `InvokeBroker` secret-state cache when `secret_state` is present, and
 * normalizes `characters` using the active host context's `normalizeCharacter`.
 *
 * @param {SystemIpcDeps} [deps]
 * @returns {Promise<Record<string, any>>}
 */
export async function fetchBootstrapMetadata(deps = {}) {
    const activeContext = getActiveHostContext();
    const invokeFn = deps.invoke
        ?? /** @type {SystemInvokeFn | undefined} */ (activeContext?.safeInvoke)
        ?? hostInvoke;
    const broker = deps.broker !== undefined
        ? deps.broker
        : (activeContext?.invokeBroker ?? getHostInvokeBroker());
    const normalizeCharacter = deps.normalizeCharacter
        ?? activeContext?.normalizeCharacter
        ?? createCharacterService({ safeInvoke: /** @type {any} */ (invokeFn) }).normalizeCharacter;

    const snapshot = await invokeFn('get_bootstrap_metadata');
    if (snapshot && snapshot.secret_state !== undefined && snapshot.secret_state !== null) {
        broker?.prime?.('secret_handle', { request: { action: 'read_state' } }, snapshot.secret_state);
    }

    const characters = Array.isArray(snapshot?.characters)
        ? snapshot.characters.map((/** @type {any} */ character) => normalizeCharacter(character))
        : [];

    return {
        ...(snapshot && typeof snapshot === 'object' ? snapshot : {}),
        characters,
    };
}

/**
 * Local backend liveness response replacing `/api/ping`.
 *
 * @returns {{ result: 'ok' }}
 */
export function pingBackend() {
    return { result: 'ok' };
}

/**
 * Local CSRF token response replacing `/csrf-token`.
 *
 * @returns {{ token: 'tauri-dummy-token' }}
 */
export function getCsrfToken() {
    return { token: 'tauri-dummy-token' };
}
