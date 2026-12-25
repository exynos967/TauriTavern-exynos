// @ts-check

import { t } from '../i18n.js';

/**
 * @typedef {{
 *   message: string;
 *   code?: string | undefined;
 *   category?: string | undefined;
 * }} ApiErrorInfo
 */

/** The API reported that a generation failed; an abort rejects with an `AbortError` instead. */
export class GenerationError extends Error {
    /**
     * @param {string} message
     * @param {any} [reported] The `error` value of the failed response
     */
    constructor(message, reported) {
        super(message);
        this.name = 'GenerationError';
        /** @type {string | undefined} */
        this.code = reported?.code;
        /** @type {string | undefined} */
        this.category = reported?.category;
    }
}

/**
 * @param {string} text
 * @param {ApiErrorInfo} apiError
 * @returns {string}
 */
export function appendApiError(text, apiError) {
    const error = `[${t`API Error`}]\n${apiError.message}`;
    return text ? `${text}\n\n${error}` : error;
}
