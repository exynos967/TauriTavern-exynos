// @ts-check

import { getSillyTavernLocale } from '../../../tauri/main/adapters/st/sillytavern-i18n.js';
import { commandErrorResponse } from '../../util/command-error-utils.js';
import { hostInvoke } from '../host-invoke.js';

/**
 * @typedef {(command: string, args?: Record<string, any>, options?: Record<string, any>) => Promise<any>} InvokeFn
 */

/**
 * @param {unknown} value
 * @returns {string}
 */
function normalizeProvider(value) {
    const trimmed = String(value ?? '').trim();
    return trimmed ? trimmed.replace(/^\/+/, '').split('/')[0] || '' : '';
}

/**
 * @param {string} message
 * @param {number} status
 * @param {unknown} [cause]
 * @returns {Error & { status: number }}
 */
function createTranslateError(message, status, cause) {
    const error = /** @type {Error & { status: number }} */ (
        cause === undefined ? new Error(message) : new Error(message, { cause })
    );
    error.status = status;
    return error;
}

/**
 * Translates single or batched text chunks directly via the native `translate_text` command.
 *
 * @param {string} provider
 * @param {Record<string, any>} payload
 * @param {InvokeFn} [invokeFn=hostInvoke]
 * @returns {Promise<string>}
 */
export async function translateText(provider, payload, invokeFn = hostInvoke) {
    const normalizedProvider = normalizeProvider(provider);
    if (!normalizedProvider) {
        throw createTranslateError('Not found: Missing translate provider', 404);
    }

    try {
        const translated = await invokeFn('translate_text', {
            provider: normalizedProvider,
            body: payload ?? {},
            locale: getSillyTavernLocale(),
        });
        return translated == null ? '' : String(translated);
    } catch (error) {
        const resolved = commandErrorResponse(error);
        throw createTranslateError(resolved.body, resolved.status, error);
    }
}
