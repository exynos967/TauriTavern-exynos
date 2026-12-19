// @ts-check

/**
 * Physical sandbox attribute for all floor iframes (spec §4.2.1).
 * `allow-same-origin` is strictly omitted so the iframe always runs in an opaque origin
 * and cannot access host DOM, cookies, storage, or Tauri IPC.
 */
export const TAVERN_HELPER_SANDBOX_ATTR = 'allow-scripts allow-forms allow-modals';

export const TAVERN_HELPER_EVENTS = Object.freeze({
    MESSAGE_RECEIVED: 'MESSAGE_RECEIVED',
    MESSAGE_UPDATED: 'MESSAGE_UPDATED',
    MESSAGE_DELETED: 'MESSAGE_DELETED',
    MESSAGE_SWIPED: 'MESSAGE_SWIPED',
    CHAT_CHANGED: 'CHAT_CHANGED',
    GENERATION_STARTED: 'GENERATION_STARTED',
    STREAM_TOKEN_RECEIVED: 'STREAM_TOKEN_RECEIVED',
    GENERATION_ENDED: 'GENERATION_ENDED',
    VARIABLES_UPDATED: 'VARIABLES_UPDATED',
    WORLDINFO_UPDATED: 'WORLDINFO_UPDATED',
});

export const HANDSHAKE_READY_TYPE = 'tt-th:ready';
export const HANDSHAKE_PORT_TYPE = 'tt-th:port';

/** Fail-fast error raised when a sandboxed card attempts unauthorized host DOM access. */
export class TavernHelperSandboxViolationError extends Error {
    /**
     * @param {string} message
     * @param {{ detail?: string; operation?: string }} [meta]
     */
    constructor(message, meta = {}) {
        super(message);
        this.name = 'TavernHelperSandboxViolationError';
        this.code = 'TAVERN_HELPER_SANDBOX_VIOLATION';
        this.detail = meta.detail ?? '';
        this.operation = meta.operation ?? '';
    }
}

/** Fail-fast error raised when a card reads an unsupported member from thin `SillyTavern.getContext()`. */
export class UnsupportedContextMemberError extends Error {
    /** @param {string} member */
    constructor(member) {
        super(
            `SillyTavern.getContext().${member} is not supported in TauriTavern's isolated TavernHelper sandbox. `
            + 'Direct host DOM, jQuery, and removed legacy extension APIs are intentionally blocked.',
        );
        this.name = 'UnsupportedContextMemberError';
        this.code = 'UNSUPPORTED_CONTEXT_MEMBER';
        this.member = member;
    }
}

/** Generates a one-time cryptographic handshake nonce for a single iframe instance. */
export function createSessionNonce() {
    const bytes = new Uint8Array(16);
    globalThis.crypto.getRandomValues(bytes);
    return Array.from(bytes, (b) => b.toString(16).padStart(2, '0')).join('');
}

/**
 * Collects read-only `--SmartTheme*` CSS custom properties from the host document
 * so sandboxed cards inherit the active theme without DOM/style-sheet access.
 *
 * @param {Element | null} [root]
 * @returns {Record<string, string>}
 */
export function collectSmartThemeCssVars(root = globalThis.document?.documentElement ?? null) {
    /** @type {Record<string, string>} */
    const vars = {};
    if (!root || typeof globalThis.getComputedStyle !== 'function') {
        return vars;
    }
    const computed = globalThis.getComputedStyle(root);
    for (let i = 0; i < computed.length; i += 1) {
        const name = computed[i];
        if (typeof name === 'string' && name.startsWith('--SmartTheme')) {
            const value = computed.getPropertyValue(name).trim();
            if (value) {
                vars[name] = value;
            }
        }
    }
    return vars;
}
