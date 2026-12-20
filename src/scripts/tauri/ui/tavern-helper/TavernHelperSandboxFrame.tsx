import { useCallback, useEffect, useRef, useState, type CSSProperties } from 'react';

import {
    mountTavernHelperSandbox,
    type TavernHelperOverlaySlotRequest,
    type TavernHelperPopupRequest,
    type TavernHelperToastRequest,
} from '../../../../tauri/main/services/tavern-helper/sandbox-host-controller.js';

export type TavernHelperViolation = {
    code: string;
    message: string;
    operation: string;
};

type ActiveOverlayState = {
    mode: 'sidebar' | 'floating' | 'fullscreen';
    title?: string;
    width?: string | number;
    height?: string | number;
};

type ExtendedMountSandboxOptions = Parameters<typeof mountTavernHelperSandbox>[0] & {
    getContext?: () => TauriTavernHelperChatContext;
    onOverlayRequest?: (request: TavernHelperOverlaySlotRequest) => void;
    onOverlayClose?: () => void;
};

type SandboxSyncMirrorOptions = number | { reset?: boolean; dataRevision?: number; revision?: number; contextEpoch?: number; epoch?: number };

type ExtendedSandboxHandle = ReturnType<typeof mountTavernHelperSandbox> & {
    updateContext?: (nextCtx: TauriTavernHelperChatContext, updateOptions?: { contextEpoch?: number; epoch?: number }) => number | false | void;
    setContext?: (nextCtx: TauriTavernHelperChatContext, updateOptions?: { contextEpoch?: number; epoch?: number }) => number | false | void;
    syncMirror?: (mirrorPatch: Record<string, unknown>, optionsOrRevision?: SandboxSyncMirrorOptions) => void;
};

export type TavernHelperSandboxFrameProps = {
    /** Raw HTML / card widget markup rendered inside the isolated opaque-origin iframe. */
    html: string;
    /** Whether `RuntimeAdmission` currently grants this floor an active iframe slot. */
    active?: boolean;
    /** Active chat context forwarded over MessagePort RPC to Rust `TavernHelperService`. */
    context?: TauriTavernHelperChatContext;
    /** Optional override bridge (defaults to `window.__TAURITAVERN__.api.tavernHelper`). */
    bridge?: TauriTavernHelperApi | null;
    /** Initial read-only snapshot exposed to thin `SillyTavern.getContext()`. */
    initialContext?: Record<string, unknown>;
    /** Initial Local Sync Mirror payload enabling 0ms synchronous reads on boot. */
    initialMirror?: Record<string, unknown> | null;
    /** Minimum height in CSS pixels (also retained as placeholder height when revoked). */
    minHeight?: number;
    /** Optional CSS class on the outer wrapper. */
    className?: string;
    /** Host handler for safe text/confirm/input popups invoked via `callGenericPopup`. */
    onPopup?: (request: TavernHelperPopupRequest) => Promise<unknown>;
    /** Host handler for sandbox `toastr.*` notifications. */
    onToast?: (request: TavernHelperToastRequest) => void;
    /** Optional host observer invoked when the sandbox opens or updates a declarative overlay slot. */
    onOverlayRequest?: (request: TavernHelperOverlaySlotRequest) => void;
    /** Optional host observer invoked when a declarative overlay slot is closed. */
    onOverlayClose?: () => void;
    /** Legacy host observer for declarative overlay slot changes (`requestOverlaySlot` / `closeOverlaySlot`). */
    onOverlaySlotChange?: (request: TavernHelperOverlaySlotRequest) => void;
    /** Callback invoked whenever a card script triggers a fail-fast sandbox violation. */
    onViolation?: (violation: TavernHelperViolation) => void;
    /** Host handler for `SillyTavern.getContext().saveChat()` (full chat persistence). */
    onSaveChat?: (context: TauriTavernHelperChatContext) => Promise<void>;
    /** Host handler for `SillyTavern.getContext().saveMetadata()` (header-only persistence). */
    onSaveMetadata?: (context: TauriTavernHelperChatContext) => Promise<void>;
};

const DEFAULT_HEIGHT_PX = 160;

const OVERLAY_BACKDROP_STYLE: CSSProperties = {
    position: 'fixed',
    inset: 0,
    zIndex: 9999,
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'center',
    backgroundColor: 'rgba(0, 0, 0, 0.62)',
    padding: '16px',
    boxSizing: 'border-box',
};

const OVERLAY_DISMISS_BTN_STYLE: CSSProperties = {
    position: 'absolute',
    inset: 0,
    width: '100%',
    height: '100%',
    border: 0,
    padding: 0,
    margin: 0,
    background: 'transparent',
    cursor: 'default',
};

const OVERLAY_HEADER_STYLE: CSSProperties = {
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'space-between',
    gap: '8px',
    padding: '8px 12px',
    borderBottom: '1px solid rgba(255, 255, 255, 0.14)',
    backgroundColor: 'var(--SmartThemeBlurTintColor, rgba(24, 24, 28, 0.96))',
    color: 'var(--SmartThemeBodyColor, #f4f4f5)',
    fontSize: '13px',
    fontWeight: 600,
    flexShrink: 0,
};

const OVERLAY_CLOSE_BTN_STYLE: CSSProperties = {
    border: '1px solid rgba(255, 255, 255, 0.2)',
    borderRadius: '4px',
    background: 'transparent',
    color: 'inherit',
    cursor: 'pointer',
    padding: '2px 8px',
    fontSize: '14px',
    lineHeight: 1.2,
};

const OVERLAY_HOST_STYLE: CSSProperties = {
    flex: '1 1 auto',
    minHeight: 0,
    overflow: 'auto',
    width: '100%',
    height: '100%',
};

function toCssSize(value: string | number | undefined, fallback: string): string {
    if (typeof value === 'number' && Number.isFinite(value) && value > 0) {
        return `${value}px`;
    }
    if (typeof value === 'string' && value.trim()) {
        return value.trim();
    }
    return fallback;
}

function getOverlayPanelStyle(overlay: ActiveOverlayState): CSSProperties {
    const base: CSSProperties = {
        position: 'relative',
        zIndex: 1,
        display: 'flex',
        flexDirection: 'column',
        backgroundColor: 'var(--SmartThemeBlurTintColor, #18181c)',
        border: '1px solid rgba(255, 255, 255, 0.16)',
        borderRadius: overlay.mode === 'fullscreen' ? '4px' : '10px',
        overflow: 'hidden',
        boxShadow: '0 20px 60px rgba(0, 0, 0, 0.5)',
        maxWidth: '100%',
        maxHeight: '100%',
    };
    if (overlay.mode === 'fullscreen') {
        return { ...base, width: '100%', height: '100%' };
    }
    if (overlay.mode === 'sidebar') {
        return {
            ...base,
            marginLeft: 'auto',
            width: toCssSize(overlay.width, 'min(420px, 92vw)'),
            height: toCssSize(overlay.height, '100%'),
        };
    }
    return {
        ...base,
        width: toCssSize(overlay.width, 'min(860px, 92vw)'),
        height: toCssSize(overlay.height, 'min(720px, 85vh)'),
    };
}

function serializeContextSignature(ctx: TauriTavernHelperChatContext | undefined): string {
    if (!ctx) return '';
    try {
        const rec = ctx as Record<string, unknown>;
        const ordered: Record<string, unknown> = {};
        for (const k of Object.keys(ctx).sort()) if (rec[k] !== undefined) ordered[k] = rec[k];
        return JSON.stringify(ordered);
    } catch { return ''; }
}

function alignMirrorEpoch(mirror: Record<string, unknown>, minEpoch: number): Record<string, unknown> {
    const needsCtx = typeof mirror['contextEpoch'] === 'number' && mirror['contextEpoch'] < minEpoch;
    const needsEp = typeof mirror['epoch'] === 'number' && mirror['epoch'] < minEpoch;
    if (!needsCtx && !needsEp) return mirror;
    return { ...mirror, ...(needsCtx ? { contextEpoch: minEpoch } : {}), ...(needsEp ? { epoch: minEpoch } : {}) };
}

/**
 * Controlled floor sandbox component for TavernHelper cards.
 *
 * Strictly mounts `<iframe sandbox="allow-scripts allow-forms allow-modals">` without
 * `allow-same-origin`, provides a host-managed declarative overlay container without
 * reloading the iframe, and preserves placeholder height when revoked by `RuntimeAdmission`.
 */
export function TavernHelperSandboxFrame({
    html,
    active = true,
    context,
    bridge,
    initialContext,
    initialMirror,
    minHeight = DEFAULT_HEIGHT_PX,
    className = '',
    onPopup,
    onToast,
    onOverlayRequest,
    onOverlayClose,
    onOverlaySlotChange,
    onViolation,
    onSaveChat,
    onSaveMetadata,
}: TavernHelperSandboxFrameProps) {
    const hostRef = useRef<HTMLDivElement | null>(null);
    const handleRef = useRef<ExtendedSandboxHandle | null>(null);
    const contextRef = useRef<TauriTavernHelperChatContext | undefined>(context);
    const initialContextRef = useRef<Record<string, unknown> | undefined>(initialContext);
    const initialMirrorRef = useRef<Record<string, unknown> | null | undefined>(initialMirror);
    const mountedContextSigRef = useRef<string>('');
    const mountedMirrorRef = useRef<Record<string, unknown> | null>(null);
    const contextEpochRef = useRef<number>(0);
    const [lastHeight, setLastHeight] = useState<number>(minHeight);
    const [violation, setViolation] = useState<TavernHelperViolation | null>(null);
    const [overlay, setOverlay] = useState<ActiveOverlayState | null>(null);
    const onPopupRef = useRef(onPopup);
    const onToastRef = useRef(onToast);
    const onOverlayRequestRef = useRef(onOverlayRequest);
    const onOverlayCloseRef = useRef(onOverlayClose);
    const onOverlaySlotChangeRef = useRef(onOverlaySlotChange);
    const onViolationRef = useRef(onViolation);
    const onSaveChatRef = useRef(onSaveChat);
    const onSaveMetadataRef = useRef(onSaveMetadata);
    const hasCustomPopup = typeof onPopup === 'function';
    const hasCustomToast = typeof onToast === 'function';
    const hasCustomSaveChat = typeof onSaveChat === 'function';
    const hasCustomSaveMetadata = typeof onSaveMetadata === 'function';

    useEffect(() => {
        contextRef.current = context;
        initialContextRef.current = initialContext;
        initialMirrorRef.current = initialMirror;
    }, [context, initialContext, initialMirror]);

    useEffect(() => {
        onPopupRef.current = onPopup;
        onToastRef.current = onToast;
        onOverlayRequestRef.current = onOverlayRequest;
        onOverlayCloseRef.current = onOverlayClose;
        onOverlaySlotChangeRef.current = onOverlaySlotChange;
        onViolationRef.current = onViolation;
        onSaveChatRef.current = onSaveChat;
        onSaveMetadataRef.current = onSaveMetadata;
    }, [onPopup, onToast, onOverlayRequest, onOverlayClose, onOverlaySlotChange, onViolation, onSaveChat, onSaveMetadata]);

    const closeOverlay = useCallback(() => {
        setOverlay(null);
        onOverlayCloseRef.current?.();
        onOverlaySlotChangeRef.current?.({ mode: 'closed' });
    }, []);

    const handleOverlayRequest = useCallback((req: TavernHelperOverlaySlotRequest) => {
        if (req.mode === 'closed') {
            closeOverlay();
            return;
        }
        setOverlay({
            mode: req.mode,
            ...(req.title ? { title: req.title } : {}),
            ...(req.width !== undefined ? { width: req.width } : {}),
            ...(req.height !== undefined ? { height: req.height } : {}),
        });
        onOverlayRequestRef.current?.(req);
        onOverlaySlotChangeRef.current?.(req);
    }, [closeOverlay]);

    useEffect(() => {
        if (!overlay) {
            return;
        }
        const onKeyDown = (event: KeyboardEvent) => {
            if (event.key === 'Escape') {
                event.preventDefault();
                closeOverlay();
            }
        };
        window.addEventListener('keydown', onKeyDown);
        return () => window.removeEventListener('keydown', onKeyDown);
    }, [overlay, closeOverlay]);

    useEffect(() => {
        if (!active) return;
        const container = hostRef.current;
        if (!container) return;
        const bootContext = contextRef.current;
        const bootInitialContext = initialContextRef.current;
        const bootInitialMirror = initialMirrorRef.current;
        const mountOptions: ExtendedMountSandboxOptions = {
            container,
            html,
            ...(bootContext ? { context: bootContext } : {}),
            getContext: () => contextRef.current ?? {},
            ...(bridge !== undefined ? { bridge } : {}),
            ...(bootInitialContext ? { initialContext: bootInitialContext } : {}),
            ...(bootInitialMirror !== undefined ? { initialMirror: bootInitialMirror } : {}),
            minHeight,
            onHeightChange: (nextHeight) => { setLastHeight(nextHeight); },
            onViolation: (nextViolation) => {
                setViolation(nextViolation);
                onViolationRef.current?.(nextViolation);
            },
            onOverlayRequest: handleOverlayRequest,
            onOverlayClose: closeOverlay,
            onOverlaySlotChange: handleOverlayRequest,
            ...(hasCustomPopup ? { onPopup: (req) => onPopupRef.current?.(req) ?? Promise.resolve(null) } : {}),
            ...(hasCustomToast ? { onToast: (req) => onToastRef.current?.(req) } : {}),
            ...(hasCustomSaveChat ? { onSaveChat: (ctx) => onSaveChatRef.current?.(ctx) ?? Promise.resolve() } : {}),
            ...(hasCustomSaveMetadata ? { onSaveMetadata: (ctx) => onSaveMetadataRef.current?.(ctx) ?? Promise.resolve() } : {}),
        };
        const handle: ExtendedSandboxHandle = mountTavernHelperSandbox(mountOptions);
        handleRef.current = handle;
        contextEpochRef.current = 0;
        mountedContextSigRef.current = serializeContextSignature(bootContext);
        mountedMirrorRef.current = bootInitialMirror ?? null;
        return () => {
            handleRef.current = null;
            contextEpochRef.current = 0;
            mountedContextSigRef.current = '';
            mountedMirrorRef.current = null;
            setViolation(null);
            setOverlay(null);
            handle.dispose();
        };
    }, [active, html, bridge, minHeight, hasCustomPopup, hasCustomToast, hasCustomSaveChat, hasCustomSaveMetadata, handleOverlayRequest, closeOverlay]);

    useEffect(() => {
        const handle = active ? handleRef.current : null;
        if (!handle) return;
        const nextContextSig = serializeContextSignature(context);
        if (nextContextSig !== mountedContextSigRef.current) {
            mountedContextSigRef.current = nextContextSig;
            if (context) {
                const nextEpoch = handle.updateContext ? handle.updateContext(context) : handle.setContext?.(context);
                if (typeof nextEpoch === 'number' && Number.isFinite(nextEpoch)) contextEpochRef.current = nextEpoch;
            }
        }
        const nextMirror = initialMirror ?? null;
        if (nextMirror !== mountedMirrorRef.current) {
            mountedMirrorRef.current = nextMirror;
            if (nextMirror) handle.syncMirror?.(alignMirrorEpoch(nextMirror, contextEpochRef.current));
        }
    }, [active, context, initialMirror]);

    if (!active) {
        return (
            <div
                className={`tt-th-sandbox-placeholder ${className}`.trim()}
                data-tt-sandbox-state="revoked"
                style={{ minHeight: `${Math.max(minHeight, lastHeight)}px` }}
            />
        );
    }

    return (
        <div
            className={`tt-th-sandbox-shell ${overlay ? `tt-th-overlay-active tt-th-overlay-${overlay.mode}` : ''} ${className}`.trim()}
            data-tt-overlay-mode={overlay ? overlay.mode : undefined}
            style={overlay ? OVERLAY_BACKDROP_STYLE : undefined}
        >
            {overlay && (
                <button
                    type="button"
                    className="tt-th-overlay-backdrop"
                    aria-label="Close overlay"
                    onClick={closeOverlay}
                    style={OVERLAY_DISMISS_BTN_STYLE}
                />
            )}
            <div
                className={overlay ? 'tt-th-overlay-panel' : 'tt-th-sandbox-panel'}
                role={overlay ? 'dialog' : undefined}
                aria-modal={overlay ? true : undefined}
                aria-label={overlay ? (overlay.title || 'TavernHelper overlay') : undefined}
                style={overlay ? getOverlayPanelStyle(overlay) : undefined}
            >
                {overlay && (
                    <div className="tt-th-overlay-header" style={OVERLAY_HEADER_STYLE}>
                        <span className="tt-th-overlay-title">{overlay.title || 'Overlay'}</span>
                        <button
                            type="button"
                            className="tt-th-overlay-close"
                            aria-label="Close overlay"
                            onClick={closeOverlay}
                            style={OVERLAY_CLOSE_BTN_STYLE}
                        >
                            &times;
                        </button>
                    </div>
                )}
                <div
                    ref={hostRef}
                    className="tt-th-sandbox-host"
                    data-tt-sandbox-state="active"
                    data-tt-sandbox-violation={violation ? violation.code : undefined}
                    style={overlay ? OVERLAY_HOST_STYLE : undefined}
                />
            </div>
        </div>
    );
}
