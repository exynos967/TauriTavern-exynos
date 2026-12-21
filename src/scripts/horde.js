import {
    main_api,
    resultCheckStatus,
    setOnlineStatus,
} from '../script.js';
import { t } from './i18n.js';

export const MIN_LENGTH = 16;

export const HORDE_UNAVAILABLE_MESSAGE = 'AI Horde is not available in TauriTavern.';

export let horde_settings = {
    models: [],
    auto_adjust_response_length: true,
    auto_adjust_context_length: false,
    trusted_workers_only: false,
};

function failHordeUnavailable() {
    const message = t`AI Horde is not available in TauriTavern.`;
    globalThis.toastr?.error?.(message, t`AI Horde`);
    throw new Error(HORDE_UNAVAILABLE_MESSAGE);
}

/**
 * Checks if Horde is online. Always returns false without issuing removed `/api/horde/*` requests.
 * @returns {Promise<boolean>}
 */
export async function checkHordeStatus() {
    return false;
}

export async function getStatusHorde() {
    setOnlineStatus('no_connection');
    return resultCheckStatus();
}

export async function adjustHordeGenerationParams() {
    failHordeUnavailable();
}

/**
 * Fail-fast stub for removed Horde generation; never issues `/api/backends/koboldhorde/generate`.
 * @returns {Promise<never>}
 */
export async function generateHorde() {
    failHordeUnavailable();
}

/**
 * Returns an empty model list without issuing removed `/api/horde/text-models` requests.
 * @returns {Promise<Array>}
 */
export async function getHordeModels() {
    return [];
}

/**
 * Retains legacy `horde_settings` fields in memory for settings compatibility without network calls.
 * @param {{ horde_settings?: Partial<typeof horde_settings> }} settings
 */
export function loadHordeSettings(settings) {
    if (settings?.horde_settings && typeof settings.horde_settings === 'object') {
        Object.assign(horde_settings, settings.horde_settings);
    }
}

export function isHordeGenerationNotAllowed() {
    if (main_api === 'koboldhorde') {
        globalThis.toastr?.error?.(t`AI Horde is not available in TauriTavern.`, t`AI Horde`);
        return true;
    }

    return false;
}

export function initHorde() {
    // AI Horde backend routes are removed in TauriTavern; no-op to prevent dead UI/network handlers.
}
