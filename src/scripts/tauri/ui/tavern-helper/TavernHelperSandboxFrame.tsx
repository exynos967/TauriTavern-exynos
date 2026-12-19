import { useEffect, useRef, useState } from 'react';

import {
    mountTavernHelperSandbox,
    type TavernHelperPopupRequest,
} from '../../../../tauri/main/services/tavern-helper/sandbox-host-controller.js';

export type TavernHelperViolation = {
    code: string;
    message: string;
    operation: string;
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
    /** Minimum height in CSS pixels (also retained as placeholder height when revoked). */
    minHeight?: number;
    /** Optional CSS class on the outer wrapper. */
    className?: string;
    /** Host handler for safe text/confirm/input popups invoked via `callGenericPopup`. */
    onPopup?: (request: TavernHelperPopupRequest) => Promise<unknown>;
    /** Callback invoked whenever a card script triggers a fail-fast sandbox violation. */
    onViolation?: (violation: TavernHelperViolation) => void;
    /** Host handler for `SillyTavern.getContext().saveChat()` (full chat persistence). */
    onSaveChat?: (context: TauriTavernHelperChatContext) => Promise<void>;
    /** Host handler for `SillyTavern.getContext().saveMetadata()` (header-only persistence). */
    onSaveMetadata?: (context: TauriTavernHelperChatContext) => Promise<void>;
};

const DEFAULT_HEIGHT_PX = 160;

/**
 * Controlled floor sandbox component for TavernHelper cards.
 *
 * Strictly mounts `<iframe sandbox="allow-scripts allow-forms allow-modals">` without
 * `allow-same-origin`, preserving height as a lightweight placeholder when revoked by
 * `RuntimeAdmission` and rebuilding cleanly from Rust branch state on re-activation.
 */
export function TavernHelperSandboxFrame({
    html,
    active = true,
    context,
    bridge,
    initialContext,
    minHeight = DEFAULT_HEIGHT_PX,
    className = '',
    onPopup,
    onViolation,
    onSaveChat,
    onSaveMetadata,
}: TavernHelperSandboxFrameProps) {
    const hostRef = useRef<HTMLDivElement | null>(null);
    const [lastHeight, setLastHeight] = useState<number>(minHeight);
    const [violation, setViolation] = useState<TavernHelperViolation | null>(null);
    const onPopupRef = useRef(onPopup);
    const onViolationRef = useRef(onViolation);
    const onSaveChatRef = useRef(onSaveChat);
    const onSaveMetadataRef = useRef(onSaveMetadata);
    const hasCustomPopup = typeof onPopup === 'function';
    const hasCustomSaveChat = typeof onSaveChat === 'function';
    const hasCustomSaveMetadata = typeof onSaveMetadata === 'function';

    useEffect(() => {
        onPopupRef.current = onPopup;
        onViolationRef.current = onViolation;
        onSaveChatRef.current = onSaveChat;
        onSaveMetadataRef.current = onSaveMetadata;
    }, [onPopup, onViolation, onSaveChat, onSaveMetadata]);

    useEffect(() => {
        if (!active) {
            return;
        }
        const container = hostRef.current;
        if (!container) {
            return;
        }
        const handle = mountTavernHelperSandbox({
            container,
            html,
            ...(context ? { context } : {}),
            ...(bridge !== undefined ? { bridge } : {}),
            ...(initialContext ? { initialContext } : {}),
            minHeight,
            onHeightChange: (nextHeight) => {
                setLastHeight(nextHeight);
            },
            onViolation: (nextViolation) => {
                setViolation(nextViolation);
                onViolationRef.current?.(nextViolation);
            },
            ...(hasCustomPopup
                ? { onPopup: (req) => onPopupRef.current?.(req) ?? Promise.resolve(null) }
                : {}),
            ...(hasCustomSaveChat
                ? { onSaveChat: (ctx) => onSaveChatRef.current?.(ctx) ?? Promise.resolve() }
                : {}),
            ...(hasCustomSaveMetadata
                ? { onSaveMetadata: (ctx) => onSaveMetadataRef.current?.(ctx) ?? Promise.resolve() }
                : {}),
        });
        return () => {
            setViolation(null);
            handle.dispose();
        };
    }, [active, html, context, bridge, initialContext, minHeight, hasCustomPopup, hasCustomSaveChat, hasCustomSaveMetadata]);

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
            ref={hostRef}
            className={`tt-th-sandbox-host ${className}`.trim()}
            data-tt-sandbox-state="active"
            data-tt-sandbox-violation={violation ? violation.code : undefined}
        />
    );
}
