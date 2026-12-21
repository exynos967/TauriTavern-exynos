// @ts-check

import { invoke, listen } from '../../../tauri-bridge.js';

const TAURI_BACKEND_ERROR_EVENT = 'tauritavern-backend-error';
const FRONTEND_BACKEND_ERROR_EVENT = 'tauritavern:backend-error';
const BACKEND_ERROR_QUEUE_KEY = '__TAURITAVERN_BACKEND_ERROR_QUEUE__';
const BACKEND_ERROR_READY_KEY = '__TAURITAVERN_BACKEND_ERROR_CONSUMER_READY__';
const MAX_BACKEND_ERROR_QUEUE_SIZE = 50;

/**
 * @typedef {{ message: string }} BackendErrorPayload
 * @typedef {Window & {
 *   __TAURITAVERN_BACKEND_ERROR_QUEUE__?: BackendErrorPayload[];
 *   __TAURITAVERN_BACKEND_ERROR_CONSUMER_READY__?: boolean;
 * }} BackendErrorWindow
 */

/**
 * @param {unknown} payload
 * @returns {BackendErrorPayload | null}
 */
function normalizeBackendErrorPayload(payload) {
    if (typeof payload === 'string') {
        const message = payload.trim();
        return message ? { message } : null;
    }

    if (!payload || typeof payload !== 'object' || Array.isArray(payload)) {
        return null;
    }

    const message = 'message' in payload && typeof payload.message === 'string'
        ? payload.message.trim()
        : '';
    return message ? { message } : null;
}

/**
 * @param {unknown} payload
 */
function publishBackendError(payload) {
    const normalized = normalizeBackendErrorPayload(payload);
    if (!normalized) {
        return;
    }

    const targetWindow = /** @type {BackendErrorWindow} */ (window);
    if (targetWindow[BACKEND_ERROR_READY_KEY]) {
        window.dispatchEvent(new CustomEvent(FRONTEND_BACKEND_ERROR_EVENT, { detail: normalized }));
        return;
    }

    const queuedErrors = Array.isArray(targetWindow[BACKEND_ERROR_QUEUE_KEY])
        ? targetWindow[BACKEND_ERROR_QUEUE_KEY]
        : [];
    queuedErrors.push(normalized);
    if (queuedErrors.length > MAX_BACKEND_ERROR_QUEUE_SIZE) {
        queuedErrors.splice(0, queuedErrors.length - MAX_BACKEND_ERROR_QUEUE_SIZE);
    }
    targetWindow[BACKEND_ERROR_QUEUE_KEY] = queuedErrors;
}

export async function installBackendErrorBridge() {
    await listen(TAURI_BACKEND_ERROR_EVENT, (/** @type {{ payload?: unknown } | null | undefined} */ event) => {
        publishBackendError(event?.payload);
    });

    const pendingErrors = await invoke('backend_error_bridge_ready');
    if (Array.isArray(pendingErrors)) {
        for (const payload of pendingErrors) {
            publishBackendError(payload);
        }
    }
}
