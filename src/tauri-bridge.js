// Core Tauri bridge for frontend modules.

import { isMobileHost } from './scripts/util/host-identity.js';
import { getInvalidatedCacheCommands } from './tauri/main/kernel/invokes/invoke-policies.js';

const SERIALIZE_TO_IPC_FN = '__TAURI_TO_IPC_KEY__';
const BARCODE_SCANNER_FORMATS = Object.freeze({
    QRCode: 'QR_CODE',
    UPC_A: 'UPC_A',
    UPC_E: 'UPC_E',
    EAN8: 'EAN_8',
    EAN13: 'EAN_13',
    Code39: 'CODE_39',
    Code93: 'CODE_93',
    Code128: 'CODE_128',
    Codabar: 'CODABAR',
    ITF: 'ITF',
    Aztec: 'AZTEC',
    DataMatrix: 'DATA_MATRIX',
    PDF417: 'PDF_417',
    GS1DataBar: 'GS1_DATA_BAR',
    GS1DataBarLimited: 'GS1_DATA_BAR_LIMITED',
    GS1DataBarExpanded: 'GS1_DATA_BAR_EXPANDED',
});

function getTauriInternals() {
    if (typeof window === 'undefined') {
        return null;
    }

    return window.__TAURI_INTERNALS__ || null;
}

function getEventPluginInternals() {
    if (typeof window === 'undefined') {
        return null;
    }

    return window.__TAURI_EVENT_PLUGIN_INTERNALS__ || null;
}

function isMobileRuntime() {
    try {
        return isMobileHost();
    } catch {
        return false;
    }
}

export function isTauriHostRuntime() {
    return typeof window !== 'undefined' && window.isTauri === true;
}

export function hasRealTauriSandboxProtocol() {
    if (!isTauriHostRuntime()) {
        return false;
    }

    const internals = getTauriInternals();
    return typeof internals?.invoke === 'function'
        && typeof internals?.convertFileSrc === 'function';
}

function isPlainObject(value) {
    if (Object.prototype.toString.call(value) !== '[object Object]') {
        return false;
    }
    const prototype = Object.getPrototypeOf(value);
    return prototype === null || prototype === Object.prototype;
}

export function withTauriArgumentAliases(args) {
    if (!isPlainObject(args)) {
        return args;
    }

    let aliased = null;
    for (const [key, value] of Object.entries(args)) {
        if (!key.includes('_')) {
            continue;
        }

        const target = aliased ?? (aliased = { ...args });
        const camelCaseKey = key.replace(/_+([a-zA-Z0-9])/g, (_, char) => char.toUpperCase());
        if (!Object.prototype.hasOwnProperty.call(target, camelCaseKey)) {
            target[camelCaseKey] = value;
        }
    }

    return aliased || args;
}

function invalidateHostCachesForCommand(command, args) {
    if (typeof window === 'undefined') {
        return;
    }

    const targets = getInvalidatedCacheCommands(command, args);
    if (targets.length === 0) {
        return;
    }

    const hostInvoke = window.__TAURITAVERN__?.invoke;
    if (typeof hostInvoke?.invalidateAll !== 'function') {
        return;
    }

    for (const target of targets) {
        hostInvoke.invalidateAll(target);
    }
}

export const invoke = (...args) => {
    const internals = getTauriInternals();
    if (typeof internals?.invoke !== 'function') {
        throw new Error('Tauri invoke is unavailable');
    }

    const normalizedArgs = args.length === 2 && isPlainObject(args[1])
        ? withTauriArgumentAliases(args[1])
        : args[1];
    const result = args.length === 2 && isPlainObject(args[1])
        ? internals.invoke(args[0], normalizedArgs)
        : internals.invoke(...args);

    if (typeof args[0] === 'string' && getInvalidatedCacheCommands(args[0], normalizedArgs).length > 0) {
        return Promise.resolve(result).finally(() => {
            invalidateHostCachesForCommand(args[0], normalizedArgs);
        });
    }

    return result;
};

function getHostSafeInvoke() {
    if (typeof window === 'undefined') {
        return null;
    }

    const fn = window.__TAURITAVERN__?.invoke?.safeInvoke;
    return typeof fn === 'function' ? fn : null;
}

async function invokeWithHostNormalization(command, args) {
    const safeInvoke = getHostSafeInvoke();
    if (safeInvoke) {
        return safeInvoke(command, args);
    }

    return args === undefined ? invoke(command) : invoke(command, args);
}

class TauriChannel {
    #onmessage;
    #nextMessageIndex = 0;
    #pendingMessages = [];
    #messageEndIndex;

    constructor(onmessage) {
        const internals = getTauriInternals();
        if (typeof internals?.transformCallback !== 'function') {
            throw new Error('Tauri Channel is unavailable');
        }

        this.#onmessage = onmessage || (() => {});
        this.id = internals.transformCallback((response) => {
            const index = response.index;
            if ('end' in response) {
                if (index == this.#nextMessageIndex) {
                    this.cleanupCallback();
                } else {
                    this.#messageEndIndex = index;
                }
                return;
            }

            const message = response.message;
            if (index == this.#nextMessageIndex) {
                this.#deliver(message);
                this.#nextMessageIndex += 1;
                while (this.#nextMessageIndex in this.#pendingMessages) {
                    const queued = this.#pendingMessages[this.#nextMessageIndex];
                    this.#deliver(queued);
                    delete this.#pendingMessages[this.#nextMessageIndex];
                    this.#nextMessageIndex += 1;
                }
                if (this.#nextMessageIndex === this.#messageEndIndex) {
                    this.cleanupCallback();
                }
            } else {
                this.#pendingMessages[index] = message;
            }
        });
    }

    #deliver(message) {
        try {
            this.#onmessage(message);
        } catch (error) {
            queueMicrotask(() => {
                throw error;
            });
        }
    }

    cleanupCallback() {
        getTauriInternals()?.unregisterCallback?.(this.id);
    }

    set onmessage(handler) {
        this.#onmessage = handler;
    }

    get onmessage() {
        return this.#onmessage;
    }

    [SERIALIZE_TO_IPC_FN]() {
        return `__CHANNEL__:${this.id}`;
    }

    toJSON() {
        return this[SERIALIZE_TO_IPC_FN]();
    }
}

export const listen = async (event, handler, options) => {
    const internals = getTauriInternals();
    if (typeof internals?.invoke !== 'function' || typeof internals?.transformCallback !== 'function') {
        throw new Error('Tauri listen is unavailable');
    }

    const target = typeof options?.target === 'string'
        ? { kind: 'AnyLabel', label: options.target }
        : (options?.target ?? { kind: 'Any' });
    const eventId = await internals.invoke('plugin:event|listen', {
        event,
        target,
        handler: internals.transformCallback(handler),
    });

    return async () => {
        getEventPluginInternals()?.unregisterListener?.(event, eventId);
        await internals.invoke('plugin:event|unlisten', { event, eventId });
    };
};

export function createChannel(onmessage) {
    return new TauriChannel(onmessage);
}

function normalizePhysicalSize(raw) {
    if (!raw || typeof raw !== 'object') {
        return raw;
    }
    const source = 'Physical' in raw ? raw.Physical : raw;
    return { type: 'Physical', width: source.width, height: source.height };
}

function normalizePhysicalPosition(raw) {
    if (!raw || typeof raw !== 'object') {
        return raw;
    }
    const source = 'Physical' in raw ? raw.Physical : raw;
    return { type: 'Physical', x: source.x, y: source.y };
}

export function getCurrentWindow() {
    const internals = getTauriInternals();
    const label = internals?.metadata?.currentWindow?.label;
    if (typeof internals?.invoke !== 'function' || typeof label !== 'string' || !label) {
        throw new Error('Tauri window API is unavailable');
    }

    const windowTarget = { kind: 'Window', label };

    return {
        label,
        isFullscreen() {
            return invoke('plugin:window|is_fullscreen', { label });
        },
        setFullscreen(value) {
            return invoke('plugin:window|set_fullscreen', { label, value });
        },
        innerSize() {
            return invoke('plugin:window|inner_size', { label }).then(normalizePhysicalSize);
        },
        outerPosition() {
            return invoke('plugin:window|outer_position', { label }).then(normalizePhysicalPosition);
        },
        onResized(handler) {
            return listen(
                'tauri://resize',
                (event) => handler({ ...event, payload: normalizePhysicalSize(event?.payload) }),
                { target: windowTarget },
            );
        },
        onMoved(handler) {
            return listen(
                'tauri://move',
                (event) => handler({ ...event, payload: normalizePhysicalPosition(event?.payload) }),
                { target: windowTarget },
            );
        },
        destroy() {
            return invoke('plugin:window|destroy', { label });
        },
    };
}

const VALID_CAMERA_PERMISSION_STATES = new Set(['granted', 'denied', 'prompt']);

function unwrapCameraPermission(result) {
    const raw = result && typeof result === 'object' && 'camera' in result
        ? result.camera
        : result;
    if (typeof raw !== 'string') {
        return 'denied';
    }
    const normalized = raw.trim().toLowerCase();
    if (normalized === 'prompt-with-rationale') {
        return 'prompt';
    }
    return VALID_CAMERA_PERMISSION_STATES.has(normalized) ? normalized : 'denied';
}

const barcodeScannerFacade = Object.freeze({
    Format: BARCODE_SCANNER_FORMATS,
    async requestPermissions() {
        return unwrapCameraPermission(await invoke('plugin:barcode-scanner|request_permissions'));
    },
    async checkPermissions() {
        return unwrapCameraPermission(await invoke('plugin:barcode-scanner|check_permissions'));
    },
    async scan(options) {
        return invoke('plugin:barcode-scanner|scan', options ? { ...options } : {});
    },
    async cancel() {
        await invoke('plugin:barcode-scanner|cancel');
    },
    async openAppSettings() {
        await invoke('plugin:barcode-scanner|open_app_settings');
    },
});

// Optional mobile-only plugin: absence on desktop is a valid state, not an error.
export function getBarcodeScanner() {
    if (typeof getTauriInternals()?.invoke !== 'function' || !isMobileRuntime()) {
        return null;
    }

    return barcodeScannerFacade;
}

export const convertFileSrc = (filePath, protocol = 'asset') => {
    const internals = getTauriInternals();
    if (typeof internals?.convertFileSrc !== 'function') {
        throw new Error('Tauri convertFileSrc is unavailable');
    }
    return internals.convertFileSrc(filePath, protocol);
};

export async function getClientVersion() {
    return invokeWithHostNormalization('get_client_version');
}

export async function checkForUpdate(channel) {
    return invokeWithHostNormalization('check_for_update', { channel });
}

export async function getTauriTavernSettings() {
    return invokeWithHostNormalization('get_tauritavern_settings');
}

export async function getWorldNames() {
    return invokeWithHostNormalization('get_world_names');
}

export async function getGenerationNotificationState() {
    return invokeWithHostNormalization('get_generation_notification_state');
}

export async function getChatBackupStorageStats() {
    return invokeWithHostNormalization('get_chat_backup_storage_stats');
}

export async function updateTauriTavernSettings(dto, credential = undefined) {
    if (!isPlainObject(dto)) {
        throw new Error('Invalid TauriTavern settings DTO');
    }

    return invokeWithHostNormalization('update_tauritavern_settings', credential ? { dto, credential } : { dto });
}

export async function exchangeOpenRouterCode(code, codeVerifier) {
    return invokeWithHostNormalization('exchange_openrouter_code', {
        dto: { code, code_verifier: codeVerifier },
    });
}

export async function getOpenRouterProviders() {
    return invokeWithHostNormalization('get_openrouter_providers');
}

export async function getOpenRouterModelProviders(model) {
    return invokeWithHostNormalization('get_openrouter_model_providers', { dto: { model } });
}

export async function getNanoGptModelProviders(model) {
    return invokeWithHostNormalization('get_nanogpt_model_providers', { dto: { model } });
}

export async function getRuntimePaths() {
    return invokeWithHostNormalization('get_runtime_paths');
}

/** Saves the folder the user picks as the next data root; `null` when they cancel. */
export async function pickDataRoot() {
    return invokeWithHostNormalization('pick_data_root');
}

export function writeClipboardText(text) {
    return invoke('plugin:clipboard-manager|write_text', { text });
}

function normalizeExternalUrl(url) {
    const value = String(url instanceof URL ? url.href : url ?? '').trim();
    if (!value) {
        throw new Error('External URL is required');
    }

    try {
        return new URL(value, window.location.href).toString();
    } catch {
        throw new Error(`Invalid external URL: ${value}`);
    }
}

export async function openExternalUrl(url, openWith) {
    const href = normalizeExternalUrl(url);
    return invoke('plugin:opener|open_url', {
        url: href,
        with: openWith,
    });
}
