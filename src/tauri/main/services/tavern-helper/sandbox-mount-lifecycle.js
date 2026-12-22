// @ts-check

import { convertFileSrc, hasRealTauriSandboxProtocol, invoke, isTauriHostRuntime } from '../../../../tauri-bridge.js';
import { HANDSHAKE_PORT_TYPE, HANDSHAKE_READY_TYPE } from './protocol.js';
import { safeInvokeHostCallback, throwTeardownErrors } from './sandbox-host-helpers.js';
import { createTrustedFrameCleanupController } from './trusted-frame-prelude.js';

/** Default maximum time to wait for a sandbox iframe to complete its MessagePort handshake. */
export const DEFAULT_HANDSHAKE_TIMEOUT_MS = 15000;

/** Violation code surfaced when mounting or handshaking a sandbox iframe fails. */
export const SANDBOX_MOUNT_FAILED_CODE = 'TAVERN_HELPER_SANDBOX_MOUNT_FAILED';

/**
 * @typedef {'mounting' | 'ready' | 'failed' | 'disposed'} SandboxLifecycleState
 */

/**
 * Mounts isolated sandbox HTML over the native `tt-sandbox` URI protocol when running in a real Tauri
 * WebView (failing closed without ever falling back to `iframe.srcdoc`), or assigns `iframe.srcdoc`
 * directly outside Tauri. Tracks registered tokens for retryable async revocation.
 *
 * @param {HTMLIFrameElement} iframe
 * @param {string} srcdocHtml
 * @param {{
 *   trustTier?: 'isolated' | 'trusted';
 *   isDisposed: () => boolean;
 *   reportError: (context: string, error: unknown) => void;
 *   onMountFailure?: (error: Error, operation: string) => void;
 * }} opts
 */
export function mountSandboxDocument(iframe, srcdocHtml, { trustTier, isDisposed, reportError, onMountFailure }) {
    /** @type {string | null} */
    let registeredToken = null;
    /** @type {Set<string>} */
    const pendingRevokeTokens = new Set();
    /** @type {Map<string, Promise<boolean>>} */
    const inFlightRevokes = new Map();
    let assignedProtocolSrc = false;
    let assignedSrcdoc = false;
    let released = false;
    let aborted = false;
    let cleared = false;

    const isStopped = () => aborted || cleared || isDisposed();

    /**
     * Schedules a retryable `revoke_sandbox_document` IPC for `token`.
     * Keeps `token` in `pendingRevokeTokens` on sync throw or rejection, deleting it only on fulfillment.
     *
     * @param {string} token
     * @returns {Promise<boolean>}
     */
    function requestRevoke(token) {
        const normalized = typeof token === 'string' ? token.trim() : '';
        if (!normalized) return Promise.resolve(true);
        pendingRevokeTokens.add(normalized);
        const existing = inFlightRevokes.get(normalized);
        if (existing) return existing;

        const attempt = Promise.resolve()
            .then(() => invoke('revoke_sandbox_document', { token: normalized }))
            .then(
                () => {
                    pendingRevokeTokens.delete(normalized);
                    return true;
                },
                (err) => {
                    reportError('revokeSandboxDocument', err);
                    return false;
                },
            )
            .finally(() => {
                if (inFlightRevokes.get(normalized) === attempt) {
                    inFlightRevokes.delete(normalized);
                }
            });

        inFlightRevokes.set(normalized, attempt);
        return attempt;
    }

    function releaseDocument() {
        released = true;
        const token = registeredToken;
        if (token) {
            registeredToken = null;
            void requestRevoke(token);
        }
    }

    function clearFailedIframeAttributes() {
        try { iframe.removeAttribute('src'); } catch { /* ignore */ }
        try { iframe.removeAttribute('srcdoc'); } catch { /* ignore */ }
    }

    /** @param {unknown} rawError @param {string} operation */
    function handleProtocolFailure(rawError, operation) {
        aborted = true;
        clearFailedIframeAttributes();
        const err = rawError instanceof Error ? rawError : new Error(String(rawError));
        reportError(operation, err);
        onMountFailure?.(err, operation);
    }

    if (trustTier === 'trusted' || !isTauriHostRuntime()) {
        if (!isStopped()) {
            iframe.srcdoc = srcdocHtml;
            assignedSrcdoc = true;
        }
    } else if (!hasRealTauriSandboxProtocol()) {
        handleProtocolFailure(
            new Error('Real Tauri host is missing required tt-sandbox protocol bridge capabilities (invoke/convertFileSrc)'),
            'checkSandboxProtocol',
        );
    } else {
        /** @type {unknown} */
        let registrationPromise;
        let syncFailed = false;
        try {
            registrationPromise = invoke('register_sandbox_document', { html: srcdocHtml });
        } catch (err) {
            syncFailed = true;
            handleProtocolFailure(err, 'registerSandboxDocument');
        }

        if (!syncFailed) {
            void Promise.resolve(registrationPromise).then(
                (rawToken) => {
                    const token = typeof rawToken === 'string' ? rawToken.trim() : '';
                    if (!token) {
                        if (isStopped()) return;
                        handleProtocolFailure(
                            new Error('register_sandbox_document returned an empty or invalid token'),
                            'registerSandboxDocument',
                        );
                        return;
                    }
                    if (isStopped()) {
                        void requestRevoke(token);
                        return;
                    }

                    /** @type {unknown} */
                    let sandboxUrl;
                    try {
                        sandboxUrl = convertFileSrc(token, 'tt-sandbox');
                    } catch (err) {
                        void requestRevoke(token);
                        handleProtocolFailure(err, 'convertSandboxFileSrc');
                        return;
                    }
                    if (typeof sandboxUrl !== 'string' || !sandboxUrl.trim()) {
                        void requestRevoke(token);
                        handleProtocolFailure(
                            new Error('convertFileSrc returned an empty tt-sandbox URL'),
                            'convertSandboxFileSrc',
                        );
                        return;
                    }

                    try {
                        iframe.src = sandboxUrl;
                        assignedProtocolSrc = true;
                    } catch (err) {
                        void requestRevoke(token);
                        handleProtocolFailure(err, 'assignSandboxIframeSrc');
                        return;
                    }

                    if (released || isStopped()) {
                        void requestRevoke(token);
                    } else {
                        registeredToken = token;
                    }
                },
                (err) => {
                    if (isStopped()) return;
                    handleProtocolFailure(err, 'registerSandboxDocument');
                },
            );
        }
    }

    return {
        releaseDocument,
        abortMount() {
            aborted = true;
            releaseDocument();
        },
        clearDocument() {
            cleared = true;
            releaseDocument();
            if (assignedProtocolSrc) {
                iframe.src = 'about:blank';
                iframe.removeAttribute('src');
                assignedProtocolSrc = false;
            }
            if (assignedSrcdoc) {
                if (trustTier === 'trusted') {
                    iframe.src = 'about:blank';
                } else {
                    iframe.srcdoc = '';
                }
                assignedSrcdoc = false;
            }
            iframe.removeAttribute('srcdoc');
        },
        hasPendingRevoke: () => pendingRevokeTokens.size > 0,
        /** @returns {Promise<boolean>} */
        retryPendingRevokes() {
            const tokens = Array.from(pendingRevokeTokens);
            if (tokens.length === 0) return Promise.resolve(true);
            return Promise.all(tokens.map((token) => requestRevoke(token)))
                .then((results) => results.every(Boolean));
        },
    };
}

/**
 * Manages the explicit sandbox mount & MessagePort handshake lifecycle state machine
 * (`mounting | ready | failed | disposed`), document registration/revocation,
 * handshake timeout, and port transfer failure containment.
 *
 * @param {{
 *   container: HTMLElement;
 *   iframe: HTMLIFrameElement;
 *   sessionNonce: string;
 *   handshakeTimeoutMs?: number;
 *   trustTier?: 'isolated' | 'trusted';
 *   isDisposed: () => boolean;
 *   reportError: (context: string, error: unknown) => void;
 *   surfaceViolation: (violation: { code: string; message: string; operation: string }) => void;
 *   onCleanupFailedMount?: () => void;
 *   onMountFailed?: (error: Error) => void;
 *   onPortMessage: (event: MessageEvent) => void;
 *   onHandshakeReady: () => void;
 * }} opts
 */
export function createSandboxMountLifecycle({
    container,
    iframe,
    sessionNonce,
    trustTier = 'isolated',
    handshakeTimeoutMs,
    isDisposed,
    reportError,
    surfaceViolation,
    onCleanupFailedMount,
    onMountFailed,
    onPortMessage,
    onHandshakeReady,
}) {
    /** @type {SandboxLifecycleState} */
    let lifecycleState = 'mounting';
    let nonceConsumed = false;
    let windowListenerAttached = false;
    /** @type {MessagePort | null} */
    let hostPort = null;
    /** @type {MessagePort | null} */
    let failedTransferPort2 = null;
    /** @type {ReturnType<typeof setTimeout> | null} */
    let handshakeTimer = null;
    /** @type {ReturnType<typeof mountSandboxDocument> | null} */
    let sandboxDoc = null;
    /** @type {ReturnType<typeof createTrustedFrameCleanupController> | null} */
    const trustedCleanup = trustTier === 'trusted'
        ? createTrustedFrameCleanupController(sessionNonce, reportError)
        : null;

    function cleanupTrustedFrame() {
        trustedCleanup?.runCleanup();
    }

    const effectiveTimeoutMs = handshakeTimeoutMs === undefined
        ? DEFAULT_HANDSHAKE_TIMEOUT_MS
        : handshakeTimeoutMs;

    function clearHandshakeTimer() {
        if (handshakeTimer !== null) {
            clearTimeout(handshakeTimer);
            handshakeTimer = null;
        }
    }

    function startHandshakeTimer() {
        if (isDisposed() || lifecycleState !== 'mounting' || handshakeTimer !== null) return;
        if (typeof effectiveTimeoutMs !== 'number' || !Number.isFinite(effectiveTimeoutMs) || effectiveTimeoutMs <= 0) {
            return;
        }
        handshakeTimer = setTimeout(() => {
            handshakeTimer = null;
            fail(
                new Error(`TavernHelper sandbox handshake timed out after ${effectiveTimeoutMs}ms`),
                'handshakeTimeout',
            );
        }, effectiveTimeoutMs);
    }

    function removeWindowListener() {
        if (!windowListenerAttached) return;
        window.removeEventListener('message', onWindowMessage);
        windowListenerAttached = false;
    }

    function closePort() {
        /** @type {unknown[]} */
        const portErrors = [];
        if (hostPort) {
            try {
                hostPort.onmessage = null;
                hostPort.close();
                hostPort = null;
            } catch (err) {
                portErrors.push(err);
            }
        }
        if (failedTransferPort2) {
            try {
                failedTransferPort2.onmessage = null;
                failedTransferPort2.close();
                failedTransferPort2 = null;
            } catch (err) {
                portErrors.push(err);
            }
        }
        throwTeardownErrors(portErrors, 'TauriTavern: Failed to close sandbox MessagePort');
    }

    /** @param {unknown} rawError @param {string} operation */
    function fail(rawError, operation) {
        if (isDisposed() || lifecycleState !== 'mounting') return;
        lifecycleState = 'failed';
        nonceConsumed = true;
        clearHandshakeTimer();
        sandboxDoc?.abortMount();
        const err = rawError instanceof Error ? rawError : new Error(String(rawError));
        surfaceViolation({
            code: SANDBOX_MOUNT_FAILED_CODE,
            message: err.message || 'TavernHelper sandbox mount failed',
            operation,
        });
        if (onCleanupFailedMount) {
            safeInvokeHostCallback('onCleanupFailedMount', () => onCleanupFailedMount(), reportError);
        } else {
            try { removeWindowListener(); } catch (e) { reportError('removeWindowMessageListener', e); }
            try { closePort(); } catch (e) { reportError('closePort', e); }
        }
        safeInvokeHostCallback('onMountFailed', () => onMountFailed?.(err), reportError);
    }

    /** @param {MessageEvent} event */
    function onWindowMessage(event) {
        if (isDisposed() || lifecycleState !== 'mounting' || nonceConsumed) return;
        if (!iframe.contentWindow || event.source !== iframe.contentWindow) return;
        const data = event.data;
        if (!data || data.type !== HANDSHAKE_READY_TYPE || data.nonce !== sessionNonce) return;

        nonceConsumed = true;
        clearHandshakeTimer();
        removeWindowListener();

        /** @type {MessageChannel | null} */
        let channel = null;
        try {
            channel = new MessageChannel();
            hostPort = channel.port1;
            hostPort.onmessage = onPortMessage;
            hostPort.start();
            iframe.contentWindow.postMessage(
                { type: HANDSHAKE_PORT_TYPE, nonce: sessionNonce },
                '*',
                [channel.port2],
            );
        } catch (err) {
            reportError('handshakePortTransfer', err);
            if (channel?.port2) failedTransferPort2 = channel.port2;
            fail(err, 'handshakePortTransfer');
            return;
        }

        lifecycleState = 'ready';
        sandboxDoc?.releaseDocument();
        onHandshakeReady();
    }

    return {
        getLifecycleState: () => lifecycleState,
        getPort: () => (lifecycleState === 'ready' ? hostPort : null),
        hasOpenPort: () => Boolean(hostPort || failedTransferPort2),
        /** @param {string} srcdocHtml */
        mountDocument(srcdocHtml) {
            window.addEventListener('message', onWindowMessage);
            windowListenerAttached = true;
            sandboxDoc = mountSandboxDocument(iframe, srcdocHtml, {
                trustTier, isDisposed,
                reportError,
                onMountFailure: (err, op) => fail(err, op),
            });
            if (lifecycleState === 'mounting') {
                container.append(iframe);
                if (lifecycleState === 'mounting') {
                    startHandshakeTimer();
                }
            }
        },
        removeWindowListener,
        cleanupTrustedFrame,
        clearDocument() {
            cleanupTrustedFrame();
            sandboxDoc?.clearDocument();
        },
        hasPendingRevoke: () => Boolean(sandboxDoc?.hasPendingRevoke()),
        retryPendingRevokes: () => sandboxDoc?.retryPendingRevokes() ?? Promise.resolve(true),
        markDisposed() {
            lifecycleState = 'disposed';
            nonceConsumed = true;
            clearHandshakeTimer();
        },
        closePort,
    };
}
