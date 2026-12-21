// @ts-check

import { invoke } from '../../../../tauri-bridge.js';
import { createSameOriginIframeLogCapture } from './same-origin-iframe-log-capture.js';
import { trimFrontendLogEntriesInPlace } from './frontend-log-retention.js';

const CONSOLE_CAPTURE_STORAGE_KEY = 'tt:devConsoleCapture';

const FLUSH_INTERVAL_MS = 250;
const MAX_FLUSH_BACKOFF_MS = 10_000;
const MAX_MESSAGE_CHARS = 3072;

/** @typedef {'debug' | 'info' | 'warn' | 'error'} FrontendLogLevel */
/** @typedef {{ id: number, timestampMs: number, level: FrontendLogLevel, message: string, target?: string }} FrontendLogEntry */

const DEFAULT_LOG_TARGET = 'main';

/**
 * @param {string | undefined} stack
 */
function stackToLines(stack) {
    if (typeof stack !== 'string' || !stack) {
        return [];
    }
    return stack.split('\n').map((line) => line.trim());
}

/**
 * Best-effort semantic source detection aligned with SillyTavern extension conventions.
 * @param {string[]} stackLines
 */
function detectLogTargetFromStack(stackLines) {
    const thirdPartyLine = stackLines.find((line) => line.includes('/scripts/extensions/third-party/'));
    if (thirdPartyLine) {
        const match = thirdPartyLine.match(/\/scripts\/extensions\/third-party\/([^/]+)\//);
        return match ? `3p:${match[1]}` : '3p';
    }

    const extensionLine = stackLines.find((line) => line.includes('/scripts/extensions/'));
    if (extensionLine) {
        const match = extensionLine.match(/\/scripts\/extensions\/([^/]+)\//);
        return match ? `ext:${match[1]}` : 'ext';
    }

    const scriptsLine = stackLines.find((line) => line.includes('/scripts/'));
    if (scriptsLine) {
        const match = scriptsLine.match(/\/(scripts\/[^?#):]+?\.(?:js|mjs|cjs))/);
        if (match) {
            return match[1];
        }
    }

    const tauriLine = stackLines.find((line) =>
        line.includes('/tauri/') && !line.includes('/services/dev-logging/'),
    );
    if (tauriLine) {
        const match = tauriLine.match(/\/(tauri\/[^?#):]+?\.(?:js|mjs|cjs))/);
        if (match) {
            return match[1];
        }
    }

    return DEFAULT_LOG_TARGET;
}

function detectCurrentLogTarget() {
    return DEFAULT_LOG_TARGET;
}

/**
 * @param {unknown} error
 */
function detectLogTargetFromError(error) {
    const stack = error && typeof error === 'object' ? /** @type {any} */ (error).stack : null;
    if (typeof stack === 'string' && stack) {
        return detectLogTargetFromStack(stackToLines(stack));
    }
    return DEFAULT_LOG_TARGET;
}

/** @type {FrontendLogEntry[]} */
const entries = [];
/** @type {Set<(entry: FrontendLogEntry) => void>} */
const subscribers = new Set();

let nextId = 1;
let backendForwardingEnabled = false;
let flushTimer = /** @type {ReturnType<typeof setTimeout> | null} */ (null);
let lastForwardedId = 0;
let consecutiveFlushFailures = 0;
// An unloading page captures nothing: its logs cannot reach the backend, and subscribers must not run during teardown.
let pageUnloading = false;

/** @type {Partial<Record<keyof Console, (...args: any[]) => void>> | null} */
let originalConsole = null;
let consoleCaptureEnabled = readConsoleCaptureBootstrapFlag();

function readConsoleCaptureBootstrapFlag() {
    try {
        return globalThis.localStorage?.getItem(CONSOLE_CAPTURE_STORAGE_KEY) === '1';
    } catch (error) {
        console.warn('TauriTavern: Failed to read dev console capture flag:', error);
        return false;
    }
}

/** @param {boolean} enabled */
function writeConsoleCaptureBootstrapFlag(enabled) {
    try {
        globalThis.localStorage?.setItem(CONSOLE_CAPTURE_STORAGE_KEY, enabled ? '1' : '0');
    } catch (error) {
        const warnFn = originalConsole?.warn ?? console.warn;
        warnFn('TauriTavern: Failed to persist dev console capture flag:', error);
    }
}

/** @param {FrontendLogEntry} entry */
function notify(entry) {
    for (const handler of subscribers) {
        try {
            handler(entry);
        } catch (error) {
            // Keep capture running, but make the failure visible.
            const errorFn = originalConsole?.error ?? console.error;
            errorFn('TauriTavern: frontend log subscriber failed:', error);
        }
    }
}

/**
 * @param {string} value
 * @param {number} maxChars
 */
function truncateString(value, maxChars) {
    const text = String(value ?? '');
    if (text.length <= maxChars) {
        return text;
    }
    if (maxChars <= 1) {
        return '…';
    }
    return `${text.slice(0, maxChars - 1)}…`;
}

/**
 * @param {unknown} value
 * @param {number} budget
 */
function formatConsoleArgPreview(value, budget) {
    try {
        if (budget <= 0) {
            return '';
        }

        if (value === null) {
            return 'null';
        }
        if (value === undefined) {
            return 'undefined';
        }

        const valueType = typeof value;
        if (valueType === 'string') {
            return truncateString(/** @type {string} */ (value), budget);
        }
        if (valueType === 'number' || valueType === 'boolean' || valueType === 'bigint') {
            return truncateString(String(value), budget);
        }
        if (valueType === 'symbol') {
            return truncateString(value.toString(), budget);
        }
        if (valueType === 'function') {
            const fn = /** @type {Function} */ (value);
            const name = String(fn.name || '').trim();
            return truncateString(name ? `[Function ${name}]` : '[Function]', budget);
        }

        if (valueType !== 'object') {
            return truncateString(String(value), budget);
        }

        const obj = /** @type {any} */ (value);

        const stack = obj?.stack;
        if (typeof stack === 'string' && stack) {
            return truncateString(stack, budget);
        }

        const message = obj?.message;
        if (typeof message === 'string' && message) {
            return truncateString(message, budget);
        }

        if (Array.isArray(obj)) {
            return truncateString(`Array(${obj.length})`, budget);
        }

        if (obj instanceof Map) {
            return truncateString(`Map(${obj.size})`, budget);
        }

        if (obj instanceof Set) {
            return truncateString(`Set(${obj.size})`, budget);
        }

        if (ArrayBuffer.isView(obj)) {
            const view = /** @type {ArrayBufferView} */ (obj);
            const name = view.constructor?.name || 'ArrayBufferView';
            const maybeLength = /** @type {any} */ (view).length;
            const length = typeof maybeLength === 'number' ? maybeLength : 0;
            return truncateString(`${name}(${length})`, budget);
        }

        let displayed = 0;
        const keys = [];
        for (const key in obj) {
            if (!Object.prototype.hasOwnProperty.call(obj, key)) {
                continue;
            }
            keys.push(key);
            displayed += 1;
            if (displayed >= 6) {
                break;
            }
        }

        const ctorName = String(obj?.constructor?.name || 'Object').trim() || 'Object';
        if (keys.length === 0) {
            return truncateString(ctorName, budget);
        }
        return truncateString(`${ctorName}{${keys.join(',')}}`, budget);
    } catch (error) {
        const errorFn = originalConsole?.error ?? console.error;
        errorFn('TauriTavern: Failed to format console log args:', error);
        return '[LogFormatError]';
    }
}

/** @param {any[]} args */
function formatConsoleArgs(args) {
    let out = '';

    for (const arg of args) {
        if (out.length >= MAX_MESSAGE_CHARS) {
            break;
        }

        const separator = out ? ' ' : '';
        const budget = MAX_MESSAGE_CHARS - out.length - separator.length;
        if (budget <= 0) {
            break;
        }

        const part = formatConsoleArgPreview(arg, budget);
        if (!part) {
            continue;
        }

        out = `${out}${separator}${part}`;
    }

    return truncateString(out, MAX_MESSAGE_CHARS);
}

/**
 * @param {FrontendLogLevel} level
 * @param {string} message
 * @param {string | undefined} [target]
 */
function push(level, message, target, alreadyTruncated = false) {
    if (pageUnloading) {
        return;
    }

    const entry = {
        id: nextId++,
        timestampMs: Date.now(),
        level,
        message: alreadyTruncated ? message : truncateString(String(message ?? ''), MAX_MESSAGE_CHARS),
        ...(target ? { target } : {}),
    };

    entries.push(entry);
    trimFrontendLogEntriesInPlace(entries);

    notify(entry);
    scheduleFlush();
}

function scheduleFlush(delayMs = FLUSH_INTERVAL_MS) {
    if (!backendForwardingEnabled || flushTimer) {
        return;
    }

    flushTimer = setTimeout(() => {
        void (async () => {
            let failed = false;
            try {
                failed = !(await flushPending());
            } finally {
                flushTimer = null;
                const lastEntry = entries.length > 0 ? entries[entries.length - 1] : null;
                if (backendForwardingEnabled && lastEntry && lastEntry.id > lastForwardedId) {
                    const nextDelay = failed
                        ? Math.min(MAX_FLUSH_BACKOFF_MS, FLUSH_INTERVAL_MS * (2 ** Math.min(consecutiveFlushFailures, 6)))
                        : FLUSH_INTERVAL_MS;
                    scheduleFlush(nextDelay);
                }
            }
        })();
    }, delayMs);
}

/** @param {unknown} error */
function reportFlushError(error) {
    const errorFn = originalConsole?.error;
    if (typeof errorFn === 'function') {
        errorFn('TauriTavern: Failed to forward frontend logs:', error);
        return;
    }

    console.error('TauriTavern: Failed to forward frontend logs:', error);
}

async function flushPending() {
    if (!backendForwardingEnabled || entries.length === 0) {
        return true;
    }

    // Entries are strictly ordered by ascending id; scan from tail to avoid O(N) full-array filter.
    let startIndex = entries.length;
    while (startIndex > 0 && (entries[startIndex - 1]?.id ?? 0) > lastForwardedId) startIndex -= 1;
    if (startIndex >= entries.length) return true;

    const payload = [];
    let lastId = lastForwardedId;
    for (let i = startIndex; i < entries.length; i += 1) {
        const entry = entries[i];
        if (!entry) continue;
        lastId = entry.id;
        payload.push({ level: entry.level, message: entry.message, ...(entry.target ? { target: entry.target } : {}) });
    }

    try {
        await invoke('devlog_handle', { request: { action: 'append_frontend_logs', entries: payload } });
        lastForwardedId = lastId;
        consecutiveFlushFailures = 0;
        return true;
    } catch (error) {
        consecutiveFlushFailures += 1;
        reportFlushError(error);
        return false;
    }
}

const iframeLogCapture = createSameOriginIframeLogCapture({
    push,
    formatConsoleArgs,
    isConsoleCaptureEnabled: () => consoleCaptureEnabled,
});

function captureWindowErrors() {
    globalThis.addEventListener('error', (event) => {
        const message = String(event?.message || 'Unknown error');
        const errorStack = event?.error && typeof event.error === 'object' ? event.error.stack : null;
        const errorMessage = event?.error && typeof event.error === 'object' ? event.error.message : null;
        const details = typeof errorStack === 'string'
            ? `\n${errorStack}`
            : typeof errorMessage === 'string'
                ? `\n${errorMessage}`
                : '';
        push('error', `${message}${details}`, detectLogTargetFromError(event?.error));
    });

    globalThis.addEventListener('unhandledrejection', (event) => {
        const reason = event?.reason;
        const stack = reason && typeof reason === 'object' ? reason.stack : null;
        const message = reason && typeof reason === 'object' ? reason.message : null;
        if (typeof stack === 'string' && stack) {
            push('error', `Unhandled rejection: ${stack}`, detectLogTargetFromError(reason));
            return;
        }
        if (typeof message === 'string' && message) {
            push('error', `Unhandled rejection: ${message}`, detectLogTargetFromError(reason));
            return;
        }
        push('error', `Unhandled rejection: ${String(reason)}`, detectLogTargetFromError(reason));
    });
}

/** @type {readonly [keyof Console, FrontendLogLevel][]} */
const PATCHED_CONSOLE_METHODS = [
    ['debug', 'debug'],
    ['log', 'info'],
    ['info', 'info'],
    ['warn', 'warn'],
    ['error', 'error'],
];

function patchConsole() {
    if (originalConsole) {
        return;
    }

    originalConsole = {
        debug: console.debug?.bind(console),
        log: console.log?.bind(console),
        info: console.info?.bind(console),
        warn: console.warn?.bind(console),
        error: console.error?.bind(console),
    };

    for (const [method, level] of PATCHED_CONSOLE_METHODS) {
        const original = originalConsole[method];
        if (!original) {
            continue;
        }
        console[method] = (...args) => {
            original(...args);
            push(level, formatConsoleArgs(args), detectCurrentLogTarget(), true);
        };
    }
}

function restoreConsole() {
    if (!originalConsole) {
        return;
    }

    if (originalConsole.debug) console.debug = originalConsole.debug;
    if (originalConsole.log) console.log = originalConsole.log;
    if (originalConsole.info) console.info = originalConsole.info;
    if (originalConsole.warn) console.warn = originalConsole.warn;
    if (originalConsole.error) console.error = originalConsole.error;

    originalConsole = null;
}

export function installFrontendLogCapture({ observeIframes = true } = {}) {
    globalThis.addEventListener('pagehide', (event) => {
        if (!event.persisted) {
            pageUnloading = true;
        }
    });
    captureWindowErrors();
    iframeLogCapture.install({ observeDom: observeIframes });

    if (consoleCaptureEnabled) {
        patchConsole();
    }
}

/** @param {HTMLIFrameElement} iframe */
export function observeFrontendLogIframe(iframe) {
    iframeLogCapture.observeIframe(iframe);
}

/** @param {boolean} enabled */
export function setFrontendLogBackendForwardingEnabled(enabled) {
    backendForwardingEnabled = Boolean(enabled);
    scheduleFlush();
}

export function isFrontendConsoleCaptureEnabled() {
    return consoleCaptureEnabled;
}

/** @param {boolean} enabled */
export function setFrontendConsoleCaptureEnabled(enabled) {
    consoleCaptureEnabled = Boolean(enabled);
    writeConsoleCaptureBootstrapFlag(consoleCaptureEnabled);

    if (consoleCaptureEnabled) {
        patchConsole();
        iframeLogCapture.scan();
        scheduleFlush();
        return;
    }

    restoreConsole();
    iframeLogCapture.restore();
}

export function getFrontendLogEntries() {
    return entries.slice();
}

/**
 * @param {(entry: FrontendLogEntry) => void} handler
 */
export function subscribeFrontendLogs(handler) {
    subscribers.add(handler);
    return () => subscribers.delete(handler);
}
