import { memo, useCallback, useEffect, useMemo, useRef, useState, useSyncExternalStore, type KeyboardEvent } from 'react';
import { Virtualizer, elementScroll, measureElement, observeElementOffset, observeElementRect, type VirtualItem } from '@tanstack/virtual-core';
import { FloorRuntimeAdmission, type FloorAdmissionStats } from '../runtime/floorAdmission.ts';
import { buildCanonicalSandboxMirror } from '../runtime/sandboxMirror.ts';
import { toErrorMessage } from '../store/storeHelpers.ts';
import type { NativeBranchStateNode, NativeChatMessage, NativeShellState, NativeShellStore } from '../types.ts';
import { ScriptActionBar } from '../../tavern-helper/ScriptActionBar.tsx';
import { TavernHelperSandboxFrame, type TavernHelperViolation } from '../../tavern-helper/TavernHelperSandboxFrame.tsx';

export type ChatWorkspaceProps = { state: NativeShellState; store: NativeShellStore; bridge: TauriTavernHelperApi };
type VirtualSnapshot = { items: readonly VirtualItem[]; totalSize: number; scrollHeight: number };
type AdmissionSnapshot = { activeFloors: ReadonlySet<string>; pinnedFloors: ReadonlySet<string>; stats: FloorAdmissionStats };

const MAX_SANDBOX_SLOTS = 6;
const SANDBOX_HTML_START_RE = /<(?:!doctype\s+html|html|style|script|div|iframe)\b/iu;
const QUICK_SLASH_PILLS: readonly { label: string; snippet: string }[] = [
    { label: '/getvar', snippet: '/getvar affection' }, { label: '/setvar', snippet: '/setvar phase=midnight' }, { label: '/gen', snippet: '/gen Continue the scene naturally.' },
];

const extractSafeDisplayText = (content: string, hasSandboxHtml: boolean): string => {
    if (!hasSandboxHtml) return content;
    const match = SANDBOX_HTML_START_RE.exec(content);
    return !match ? content : (match.index > 0 ? content.slice(0, match.index).trim() : '');
};

const extractSandboxHtml = (content: string): string => {
    const match = SANDBOX_HTML_START_RE.exec(content);
    return match && match.index > 0 ? content.slice(match.index) : content;
};

function extractSlashOutcome(raw: unknown): {
    notice: string | null;
    mutations: { mutatedChat?: boolean; mutatedVariables?: boolean; mutatedWorldInfo?: boolean; triggerRequested?: boolean };
} {
    if (typeof raw !== 'object' || raw === null) return { notice: null, mutations: {} };
    const r = raw as Record<string, unknown>;
    const echoes = Array.isArray(r['echoes']) ? r['echoes'] : [];
    const notice = (typeof echoes[0] === 'string' && echoes[0]) || (typeof r['pipe'] === 'string' && r['pipe']) || null;
    return {
        notice,
        mutations: {
            ...(typeof r['mutatedChat'] === 'boolean' ? { mutatedChat: r['mutatedChat'] } : {}),
            ...(typeof r['mutatedVariables'] === 'boolean' ? { mutatedVariables: r['mutatedVariables'] } : {}),
            ...(typeof r['mutatedWorldInfo'] === 'boolean' ? { mutatedWorldInfo: r['mutatedWorldInfo'] } : {}),
            ...(typeof r['triggerRequested'] === 'boolean' ? { triggerRequested: r['triggerRequested'] } : {}),
        },
    };
}

function buildBaseChatContext(
    avatar: string | null, characterName: string | undefined, chatFile: string | null, stableChatId: string | null, presetName: string | null,
): TauriTavernHelperChatContext {
    const stem = avatar ? avatar.replace(/\.png$/iu, '') : '';
    return {
        ...(stem && chatFile ? { chatRef: { kind: 'character' as const, characterId: stem, fileName: chatFile } } : {}),
        ...(stableChatId ? { stableChatId } : {}), ...(stem ? { characterId: stem } : {}),
        ...(characterName ? { characterName } : {}), ...(presetName ? { presetName } : {}), userName: '调查员',
    };
}

const sameVirtualItems = (a: readonly VirtualItem[], b: readonly VirtualItem[]): boolean =>
    a.length === b.length && a.every((l, i) => Boolean(b[i] && l.key === b[i].key && l.index === b[i].index && l.start === b[i].start && l.size === b[i].size));
const sameStringSet = (a: ReadonlySet<string>, b: ReadonlySet<string>): boolean =>
    a.size === b.size && Array.from(a).every((item) => b.has(item));

function createVirtualListStore() {
    let scrollEl: HTMLDivElement | null = null;
    let currentMessages: NativeChatMessage[] = [];
    let currentChatKey = 'chat';
    let isEnabled = true;
    const listeners = new Set<() => void>();
    let snapshot: VirtualSnapshot = { items: [], totalSize: 0, scrollHeight: 0 };
    let rafId: number | null = null;

    const emitIfChanged = () => {
        const nextItems = virtualizer.getVirtualItems();
        const nextTotal = virtualizer.getTotalSize();
        const nextHeight = virtualizer.scrollRect?.height ?? 0;
        if (snapshot.totalSize === nextTotal && snapshot.scrollHeight === nextHeight && sameVirtualItems(snapshot.items, nextItems)) return;
        snapshot = { items: nextItems.slice(), totalSize: nextTotal, scrollHeight: nextHeight };
        for (const listener of Array.from(listeners)) listener();
    };
    const scheduleEmit = () => {
        if (typeof requestAnimationFrame !== 'function') { emitIfChanged(); return; }
        if (rafId !== null) return;
        rafId = requestAnimationFrame(() => { rafId = null; emitIfChanged(); });
    };
    const makeOptions = () => ({
        count: currentMessages.length, enabled: isEnabled, getScrollElement: () => scrollEl,
        estimateSize: (index: number) => (currentMessages[index]?.hasSandboxHtml ? 280 : 140),
        getItemKey: (index: number) => `${currentChatKey}:${currentMessages[index]?.id ?? index}`,
        overscan: 3, scrollToFn: elementScroll, observeElementRect, observeElementOffset, measureElement,
        onChange: () => { scheduleEmit(); },
    });
    const virtualizer = new Virtualizer<HTMLDivElement, HTMLDivElement>(makeOptions());

    const attach = (element: HTMLDivElement | null) => {
        scrollEl = element; virtualizer.setOptions(makeOptions()); virtualizer._willUpdate();
        const cleanup = virtualizer._didMount(); emitIfChanged();
        return () => {
            if (rafId !== null && typeof cancelAnimationFrame === 'function') { cancelAnimationFrame(rafId); rafId = null; }
            scrollEl = null; cleanup();
        };
    };
    return {
        subscribe: (listener: () => void) => { listeners.add(listener); return () => { listeners.delete(listener); }; },
        getSnapshot: () => snapshot,
        attach,
        sync: (messages: NativeChatMessage[], enabled: boolean, chatKey: string) => {
            currentMessages = messages; isEnabled = enabled; currentChatKey = chatKey;
            virtualizer.setOptions(makeOptions()); virtualizer._willUpdate(); emitIfChanged();
        },
        measureRow: (element: HTMLDivElement | null) => { if (element) virtualizer.measureElement(element); },
        scrollToBottom: () => {
            if (!scrollEl || currentMessages.length === 0) return;
            if ((virtualizer.scrollRect?.height ?? 0) > 0) virtualizer.scrollToIndex(currentMessages.length - 1, { align: 'end' });
            else scrollEl.scrollTop = scrollEl.scrollHeight;
        },
    };
}

function createFloorAdmissionStore(maxActiveSlots = MAX_SANDBOX_SLOTS) {
    const admission = new FloorRuntimeAdmission(maxActiveSlots);
    const pinned = new Set<string>();
    const listeners = new Set<() => void>();
    let snapshot: AdmissionSnapshot = { activeFloors: new Set<string>(), pinnedFloors: new Set<string>(), stats: admission.getStats() };

    const syncSnapshot = () => {
        const nextActive = new Set<string>(admission.getActiveFloors());
        const nextPinned = new Set<string>(pinned);
        const nextStats = admission.getStats();
        if (sameStringSet(snapshot.activeFloors, nextActive) && sameStringSet(snapshot.pinnedFloors, nextPinned)
            && snapshot.stats.activeCount === nextStats.activeCount && snapshot.stats.pinnedCount === nextStats.pinnedCount) return;
        snapshot = { activeFloors: nextActive, pinnedFloors: nextPinned, stats: nextStats };
        for (const listener of Array.from(listeners)) listener();
    };

    return {
        subscribe: (listener: () => void) => { listeners.add(listener); return () => { listeners.delete(listener); }; },
        getSnapshot: () => snapshot,
        setVisibleFloors: (keys: string[]) => { admission.setVisibleFloors(keys); syncSnapshot(); },
        pinFloor: (key: string) => { pinned.add(key); admission.pinFloor(key); syncSnapshot(); },
        unpinFloor: (key: string) => { pinned.delete(key); admission.unpinFloor(key); syncSnapshot(); },
        reset: () => { admission.reset(); pinned.clear(); syncSnapshot(); },
    };
}

type FloorAdmissionStore = ReturnType<typeof createFloorAdmissionStore>;

const sameMirrorMsg = (a: NativeChatMessage, b: NativeChatMessage): boolean => a === b || (a.id === b.id && a.messageId === b.messageId && a.swipeId === b.swipeId && a.role === b.role && a.name === b.name && a.content === b.content && a.swipes.length === b.swipes.length && a.swipes.every((s, i) => s === b.swipes[i]));

export function createFloorMirrorMemo() {
    let baseRev = 0; let lastDeps: readonly unknown[] | null = null; let stableMsgs: NativeChatMessage[] = []; let mirrorState: NativeShellState | null = null;
    const byFloor = new Map<string, { baseRev: number; msgId: number; swipeId: number; floorRev: number; mirror: Record<string, unknown> }>();
    const committedById = new Map<string, NativeChatMessage>();
    return {
        prepare(state: NativeShellState, ctxSig: string): void {
            const sid = state.streamingMessageId;
            if (lastDeps && lastDeps[0] !== ctxSig) { byFloor.clear(); committedById.clear(); } else if (!sid) committedById.clear();
            const next = state.messages.flatMap((m) => {
                if (m.id !== sid) { committedById.set(m.id, m); return [m]; }
                if (m.id.startsWith('ast-stream-')) return [];
                const snap = committedById.get(m.id) ?? m; committedById.set(m.id, snap); return [snap];
            });
            if (next.length !== stableMsgs.length || next.some((m, i) => !stableMsgs[i] || !sameMirrorMsg(m, stableMsgs[i]))) stableMsgs = next;
            const deps: readonly unknown[] = [ctxSig, state.chatVariables, state.globalVariables, state.scopedVariables, stableMsgs, state.activeStateId, state.worldBooks, state.selectedWorldBook, state.characters];
            if (mirrorState && lastDeps && lastDeps.every((v, i) => Object.is(v, deps[i]))) return;
            baseRev += 1; lastDeps = deps; mirrorState = { ...state, messages: stableMsgs };
        },
        getForFloor(floorKey: string, msgId: number, swipeId: number, fallback: NativeShellState): Record<string, unknown> {
            const hit = byFloor.get(floorKey);
            if (hit && hit.baseRev === baseRev && hit.msgId === msgId && hit.swipeId === swipeId) return hit.mirror;
            const floorRev = hit ? Math.max(baseRev, hit.floorRev + 1) : baseRev;
            const mirror = buildCanonicalSandboxMirror(mirrorState ?? fallback, { contextEpoch: 0, revision: floorRev, messageId: msgId, swipeId });
            byFloor.set(floorKey, { baseRev, msgId, swipeId, floorRev, mirror }); return mirror;
        },
    };
}

function BranchDagStrip({ branchStates, activeStateId, admissionStats, hasMoreBefore, startIndex, totalMessages }: {
    branchStates: NativeBranchStateNode[]; activeStateId: string | null; admissionStats: FloorAdmissionStats;
    hasMoreBefore: boolean; startIndex: number; totalMessages: number;
}) {
    const tailEnd = Math.max(startIndex, totalMessages - 1);
    return (
        <div className="tt-ns-branch-strip" role="region" aria-label="Branch state DAG">
            <span className="tt-ns-msg-floor-tag">Branch DAG</span>
            {branchStates.length === 0 ? (
                <span className="tt-ns-pill">Root branch · 0 committed states</span>
            ) : branchStates.map((node) => (
                <span key={node.stateId} className={`tt-ns-pill${node.stateId === activeStateId ? ' is-accent' : ''}`} data-tt-branch-state={node.stateId} title={`State ${node.stateId}${node.parentStateId ? ` ← ${node.parentStateId}` : ' (root)'}`}>
                    <strong>{node.stateId}</strong><span>{node.parentStateId ? `← ${node.parentStateId}` : 'root'}</span><span>· {Object.keys(node.variables).length} vars</span>
                </span>
            ))}
            {hasMoreBefore && <span className="tt-ns-pill is-info">Showing tail {startIndex}–{tailEnd} of {totalMessages}</span>}
            <span className="tt-ns-pill" style={{ marginLeft: 'auto' }}>
                Sandboxes {admissionStats.activeCount}/{admissionStats.maxActiveSlots}
                {admissionStats.pinnedCount > 0 ? ` · ${admissionStats.pinnedCount} pinned` : ''}
            </span>
        </div>
    );
}

type ChatMessageCardProps = {
    msg: NativeChatMessage; floorKey: string; isStreaming: boolean; isGenerating: boolean;
    isMutatingMessages: boolean; indexAuthoritative: boolean; isAdmitted: boolean; isPinned: boolean;
    violation: TavernHelperViolation | null; baseContext: TauriTavernHelperChatContext;
    mirrorSnapshot: Record<string, unknown> | null; store: NativeShellStore; admissionStore: FloorAdmissionStore;
    bridge: TauriTavernHelperApi; onFloorViolation: (floorKey: string, violation: TavernHelperViolation) => void;
};

const ChatMessageCard = memo(function ChatMessageCard({
    msg, floorKey, isStreaming, isGenerating, isMutatingMessages, indexAuthoritative, isAdmitted, isPinned, violation,
    baseContext, mirrorSnapshot, store, admissionStore, bridge, onFloorViolation,
}: ChatMessageCardProps) {
    const [editing, setEditing] = useState(false);
    const [editDraft, setEditDraft] = useState(msg.content);
    const [savingEdit, setSavingEdit] = useState(false);

    const floorContext = useMemo<TauriTavernHelperChatContext>(
        () => ({ ...baseContext, messageId: msg.messageId, swipeId: msg.swipeId }),
        [baseContext, msg.messageId, msg.swipeId],
    );
    const handleOverlayRequest = useCallback(() => { admissionStore.pinFloor(floorKey); }, [admissionStore, floorKey]);
    const handleOverlayClose = useCallback(() => { admissionStore.unpinFloor(floorKey); }, [admissionStore, floorKey]);
    const handleViolation = useCallback((v: TavernHelperViolation) => { onFloorViolation(floorKey, v); }, [floorKey, onFloorViolation]);

    const saveEdit = async () => {
        if (!indexAuthoritative) return;
        setSavingEdit(true);
        try { await store.editMessage(msg.messageId, editDraft); setEditing(false); } catch { /* store holds error */ } finally { setSavingEdit(false); }
    };

    const totalSwipes = msg.swipes.length;
    const prevSwipeIdx = totalSwipes > 1 ? (msg.swipeId - 1 + totalSwipes) % totalSwipes : 0;
    const nextSwipeIdx = totalSwipes > 1 ? (msg.swipeId + 1) % totalSwipes : 0;
    const roleClass = msg.role === 'user' ? ' is-user' : (msg.role === 'system' || msg.isSystem ? ' is-system' : '');
    const safeText = extractSafeDisplayText(msg.content, Boolean(msg.hasSandboxHtml));
    const sandboxHtml = msg.hasSandboxHtml ? extractSandboxHtml(msg.content) : '';
    const mutateDisabled = isGenerating || isMutatingMessages || !indexAuthoritative;
    const syncTip = indexAuthoritative ? undefined : 'Index sync pending';

    return (
        <article className={`tt-ns-msg-card${roleClass}`} data-tt-floor-index={msg.messageId} data-tt-message-id={msg.id}>
            <header className="tt-ns-msg-header">
                <div className="tt-ns-msg-author">
                    <span className={`tt-ns-pill${msg.role === 'assistant' ? ' is-accent' : msg.role === 'user' ? ' is-info' : ''}`}>{msg.role}</span>
                    <span>{msg.name}</span>
                    <span className="tt-ns-msg-floor-tag">#{msg.messageId}</span>
                    {msg.sendDate && <span className="tt-ns-msg-floor-tag">{msg.sendDate}</span>}
                    {msg.stateId && <span className="tt-ns-pill">{msg.stateId}</span>}
                    {isStreaming && <span className="tt-ns-pill is-warning">Streaming…</span>}
                </div>
                <div className="tt-ns-msg-actions">
                    {totalSwipes > 1 && (
                        <>
                            <button type="button" className="tt-ns-btn is-sm" aria-label={`Previous swipe for floor #${msg.messageId}`} title={syncTip} disabled={mutateDisabled} onClick={() => { void store.switchSwipe(msg.messageId, prevSwipeIdx).catch(() => {}); }}>←</button>
                            <span className="tt-ns-msg-floor-tag" aria-label={`Swipe ${msg.swipeId + 1} of ${totalSwipes}`}>{msg.swipeId + 1}/{totalSwipes}</span>
                            <button type="button" className="tt-ns-btn is-sm" aria-label={`Next swipe for floor #${msg.messageId}`} title={syncTip} disabled={mutateDisabled} onClick={() => { void store.switchSwipe(msg.messageId, nextSwipeIdx).catch(() => {}); }}>→</button>
                        </>
                    )}
                    <button type="button" className="tt-ns-btn is-sm" title={syncTip} disabled={mutateDisabled} onClick={() => { if (!editing) setEditDraft(msg.content); setEditing((p) => !p); }}>
                        {editing ? 'Cancel' : 'Edit'}
                    </button>
                    <button type="button" className="tt-ns-btn is-sm" title={syncTip} disabled={mutateDisabled} onClick={() => { void store.forkBranchFromMessage(msg.messageId).catch(() => {}); }}>Fork Branch</button>
                    <button type="button" className="tt-ns-btn is-sm is-danger" title={syncTip} disabled={mutateDisabled} onClick={() => { void store.deleteMessage(msg.messageId).catch(() => {}); }}>Delete</button>
                </div>
            </header>

            {msg.reasoning && msg.reasoning.trim().length > 0 && (
                <details className="tt-ns-msg-reasoning">
                    <summary>Reasoning</summary>
                    <div style={{ marginTop: '6px', whiteSpace: 'pre-wrap' }}>{msg.reasoning}</div>
                </details>
            )}

            {editing ? (
                <div className="tt-ns-field">
                    <textarea className="tt-ns-textarea" aria-label={`Edit message floor #${msg.messageId}`} value={editDraft} onChange={(e) => setEditDraft(e.target.value)} />
                    <div className="tt-ns-row">
                        <button type="button" className="tt-ns-btn is-primary is-sm" title={syncTip} disabled={savingEdit || mutateDisabled} onClick={() => { void saveEdit(); }}>{savingEdit ? 'Saving…' : 'Save Edit'}</button>
                        <button type="button" className="tt-ns-btn is-sm" disabled={savingEdit} onClick={() => setEditing(false)}>Cancel</button>
                    </div>
                </div>
            ) : (
                (safeText.length > 0 || !msg.hasSandboxHtml) && <div className="tt-ns-msg-content">{safeText}</div>
            )}

            {msg.hasSandboxHtml && (
                <div className="tt-ns-sandbox-wrap" data-tt-sandbox-floor={floorKey}>
                    <div className="tt-ns-sandbox-bar">
                        <div className="tt-ns-row">
                            <span className={`tt-ns-pill ${isStreaming ? 'is-warning' : isAdmitted ? 'is-success' : 'is-warning'}`}>
                                {isStreaming ? 'Streaming HTML…' : isAdmitted ? 'Active Sandbox' : 'Suspended (LRU)'}
                            </span>
                            {isPinned && <span className="tt-ns-pill is-accent">Pinned</span>}
                            {violation && <span className="tt-ns-pill is-danger" title={violation.message}>{violation.code}</span>}
                        </div>
                        {!isStreaming && (
                            <button type="button" className="tt-ns-btn is-sm" aria-pressed={isPinned} onClick={() => (isPinned ? admissionStore.unpinFloor(floorKey) : admissionStore.pinFloor(floorKey))}>
                                {isPinned ? 'Unpin' : 'Pin'}
                            </button>
                        )}
                    </div>
                    {isStreaming ? <div className="tt-ns-sandbox-streaming">Streaming HTML widget… (mounts when complete)</div> : (
                        <TavernHelperSandboxFrame html={sandboxHtml} active={isAdmitted} context={floorContext} bridge={bridge} initialMirror={mirrorSnapshot} onOverlayRequest={handleOverlayRequest} onOverlayClose={handleOverlayClose} onViolation={handleViolation} />
                    )}
                </div>
            )}
        </article>
    );
});

function ChatComposerDock({ state, store, baseContext, activeCharacterName }: {
    state: NativeShellState; store: NativeShellStore; baseContext: TauriTavernHelperChatContext; activeCharacterName: string;
}) {
    const [draft, setDraft] = useState(''); const [impersonating, setImpersonating] = useState(false); const [slashNotice, setSlashNotice] = useState<string | null>(null);
    const textareaRef = useRef<HTMLTextAreaElement | null>(null);
    const streamingMsg = state.streamingMessageId ? state.messages.find((m) => m.id === state.streamingMessageId) : undefined;
    const canMutateTail = state.messages[state.messages.length - 1]?.role === 'assistant' && state.indexAuthoritative && !state.needsChatReload;

    const handleSubmit = async () => {
        const trimmed = draft.trim();
        if (!trimmed || state.isGenerating || impersonating) return;
        setSlashNotice(null);
        try {
            if (trimmed.startsWith('/')) {
                if (/^\/gen\b/iu.test(trimmed)) { await store.sendMessage(trimmed.replace(/^\/gen\s*/iu, '') || 'Continue the scene.', { mode: 'chat' }); setDraft(''); return; }
                const outcome = extractSlashOutcome(await store.client.triggerSlash(baseContext, trimmed));
                await store.applySlashMutations(outcome.mutations);
                setSlashNotice(outcome.notice ?? `Executed ${trimmed}`); setDraft(''); return;
            }
            await store.sendMessage(trimmed, { mode: 'chat' }); setDraft('');
        } catch (err) { setSlashNotice(toErrorMessage(err)); }
    };

    const handleImpersonate = async () => {
        if (state.isGenerating || impersonating) return;
        setImpersonating(true); setSlashNotice(null);
        try {
            const prompt = draft.trim() || `Write the next in-character user reply addressing ${activeCharacterName}.`;
            const modelId = state.selectedModelId.trim();
            const res = await store.client.streamChatCompletion({
                context: baseContext, messages: state.messages, userPrompt: prompt, mode: 'impersonate', impersonatePrompt: prompt,
                ...(state.selectedPresetName ? { presetName: state.selectedPresetName } : {}),
                ...(state.selectedConnectionId ? { connectionRef: state.selectedConnectionId } : {}),
                ...(modelId ? { modelId } : {}),
            }, { onToken: (_d, fullText) => setDraft(fullText) });
            if (res.text) setDraft(res.text);
        } catch (err) { setSlashNotice(toErrorMessage(err)); }
        finally { setImpersonating(false); }
    };

    const handleKeyDown = (event: KeyboardEvent<HTMLTextAreaElement>) => {
        if (event.key === 'Enter' && !event.shiftKey && !event.nativeEvent.isComposing) { event.preventDefault(); void handleSubmit(); }
    };

    return (
        <div className="tt-ns-composer-dock">
            <div className="tt-ns-composer-inner">
                <ScriptActionBar
                    snapshot={state.scriptRuntimeSnapshot}
                    onTriggerButton={(target, buttonName) => { void store.triggerScriptButton(target, buttonName).catch(() => {}); }}
                    onApproveScript={(target) => store.approveScript(target).catch(() => {})}
                    onRevokeScriptApproval={(target) => store.revokeScriptApproval(target).catch(() => {})}
                    onDismissViolations={() => store.dismissScriptViolations()}
                />
                <div className="tt-ns-composer-controls">
                    <div className="tt-ns-row" role="toolbar" aria-label="Quick slash commands">
                        {QUICK_SLASH_PILLS.map((pill) => (
                            <button key={pill.label} type="button" className="tt-ns-btn is-sm" onClick={() => { setDraft(pill.snippet); textareaRef.current?.focus(); }}>{pill.label}</button>
                        ))}
                        {state.llmConnections.length > 0 && (
                            <select className="tt-ns-select is-compact" aria-label="Active LLM connection" value={state.selectedConnectionId ?? ''} onChange={(e) => store.selectConnection(e.target.value || null)}>
                                <option value="">Default LLM route</option>
                                {state.llmConnections.map((conn) => <option key={conn.id} value={conn.id}>{conn.name}</option>)}
                            </select>
                        )}
                        {(state.selectedConnectionId || state.llmConnections.length > 0) && (
                            <input className="tt-ns-input" style={{ maxWidth: '160px', padding: '4px 8px', fontSize: '12px' }} aria-label="Active model ID" placeholder="Model ID (optional)" value={state.selectedModelId} onChange={(e) => store.selectModelId(e.target.value)} />
                        )}
                    </div>
                    <div className="tt-ns-row">
                        {state.isGenerating ? <span className="tt-ns-pill is-warning" role="status">Streaming{streamingMsg ? ` · ${streamingMsg.content.length} chars` : '…'}</span>
                            : impersonating ? <span className="tt-ns-pill is-info" role="status">Impersonating…</span>
                            : slashNotice ? <span className="tt-ns-pill is-info" role="status">{slashNotice}</span>
                            : <span className="tt-ns-pill" role="status">{activeCharacterName} · {state.messages.length} floors</span>}
                    </div>
                </div>
                <textarea
                    ref={textareaRef} className="tt-ns-textarea" aria-label="Chat message composer"
                    placeholder="Write a message or /slash command (Enter to send, Shift+Enter for newline)…"
                    value={draft} onChange={(e) => setDraft(e.target.value)} onKeyDown={handleKeyDown}
                />
                <div className="tt-ns-composer-controls">
                    <span className="tt-ns-msg-floor-tag">{state.selectedChatFile ?? 'No chat selected'}</span>
                    <div className="tt-ns-composer-actions">
                        {state.needsChatReload && !state.isGenerating && (
                            <button type="button" className="tt-ns-btn is-primary" disabled={impersonating} onClick={() => { void store.refreshActiveChat().catch(() => {}); }}>Reload Chat</button>
                        )}
                        {state.canRetryLastMessage && !state.isGenerating && (
                            <button type="button" className="tt-ns-btn" disabled={impersonating} onClick={() => { void store.retryLastMessage().catch(() => {}); }}>Retry Last</button>
                        )}
                        <button type="button" className="tt-ns-btn" disabled={state.isGenerating || impersonating || !canMutateTail} onClick={() => { void store.sendMessage('', { mode: 'regenerate' }).catch(() => {}); }}>Regenerate</button>
                        <button type="button" className="tt-ns-btn" disabled={state.isGenerating || impersonating || !canMutateTail} onClick={() => { void store.sendMessage('', { mode: 'continue' }).catch(() => {}); }}>Continue</button>
                        <button type="button" className="tt-ns-btn" disabled={state.isGenerating || impersonating} onClick={() => { void handleImpersonate(); }}>Impersonate</button>
                        {state.isGenerating && <button type="button" className="tt-ns-btn is-danger" onClick={() => { void store.stopGeneration().catch(() => {}); }}>Stop</button>}
                        <button type="button" className="tt-ns-btn is-primary" disabled={state.isGenerating || impersonating || !draft.trim()} onClick={() => { void handleSubmit(); }}>Send</button>
                    </div>
                </div>
            </div>
        </div>
    );
}

export function ChatWorkspace({ state, store, bridge }: ChatWorkspaceProps) {
    const scrollerRef = useRef<HTMLDivElement | null>(null);
    const prevMessageCountRef = useRef<number>(state.messages.length);
    const prevStableChatIdRef = useRef<string | null>(state.stableChatId);
    const [virtualStore] = useState(createVirtualListStore);
    const [admissionStore] = useState(() => createFloorAdmissionStore(MAX_SANDBOX_SLOTS));
    const [mirrorMemo] = useState(createFloorMirrorMemo);
    const [violationsByFloor, setViolationsByFloor] = useState<Record<string, TavernHelperViolation>>({});

    const virtualSnapshot = useSyncExternalStore(virtualStore.subscribe, virtualStore.getSnapshot, virtualStore.getSnapshot);
    const admissionSnapshot = useSyncExternalStore(admissionStore.subscribe, admissionStore.getSnapshot, admissionStore.getSnapshot);
    const activeCharacter = useMemo(() => state.characters.find((c) => c.avatar === state.selectedCharacterAvatar), [state.characters, state.selectedCharacterAvatar]);
    const activeCharacterName = activeCharacter?.name ?? 'Assistant';
    const chatPrefix = state.stableChatId ?? 'chat';

    const baseContext = useMemo(
        () => buildBaseChatContext(state.selectedCharacterAvatar, activeCharacter?.name, state.selectedChatFile, state.stableChatId, state.selectedPresetName),
        [state.selectedCharacterAvatar, activeCharacter?.name, state.selectedChatFile, state.stableChatId, state.selectedPresetName],
    );
    const mirrorCtxSig = `${state.stableChatId ?? ''}|${state.selectedCharacterAvatar ?? ''}|${state.selectedChatFile ?? ''}|${state.selectedPresetName ?? ''}`;
    mirrorMemo.prepare(state, mirrorCtxSig);

    useEffect(() => virtualStore.attach(scrollerRef.current), [virtualStore]);
    useEffect(() => {
        if (prevStableChatIdRef.current !== state.stableChatId) { prevStableChatIdRef.current = state.stableChatId; admissionStore.reset(); }
    }, [admissionStore, state.stableChatId]);
    useEffect(() => {
        virtualStore.sync(state.messages, state.settings.chatVirtualizationEnabled, chatPrefix);
        if (state.messages.length > prevMessageCountRef.current) virtualStore.scrollToBottom();
        prevMessageCountRef.current = state.messages.length;
    }, [virtualStore, state.messages, state.settings.chatVirtualizationEnabled, chatPrefix]);

    const useFallbackList = !state.settings.chatVirtualizationEnabled || (virtualSnapshot.items.length === 0 && state.messages.length > 0);
    const visibleSandboxKeys = useMemo(() => (useFallbackList ? state.messages.map((_, i) => i) : virtualSnapshot.items.map((item) => item.index))
        .flatMap((idx) => { const m = state.messages[idx]; return m?.hasSandboxHtml && m.id !== state.streamingMessageId ? [`${chatPrefix}:${m.id}`] : []; }),
    [useFallbackList, state.messages, state.streamingMessageId, virtualSnapshot.items, chatPrefix]);

    useEffect(() => { admissionStore.setVisibleFloors(visibleSandboxKeys); }, [admissionStore, visibleSandboxKeys]);
    const handleFloorViolation = useCallback((key: string, v: TavernHelperViolation) => { setViolationsByFloor((p) => ({ ...p, [key]: v })); }, []);

    const renderCard = (msg: NativeChatMessage, floorKey: string) => (
        <ChatMessageCard
            key={floorKey} msg={msg} floorKey={floorKey} isStreaming={state.streamingMessageId === msg.id}
            isGenerating={state.isGenerating} isMutatingMessages={state.isMutatingMessages} indexAuthoritative={state.indexAuthoritative && !state.needsChatReload}
            isAdmitted={admissionSnapshot.activeFloors.has(floorKey)} isPinned={admissionSnapshot.pinnedFloors.has(floorKey)}
            violation={violationsByFloor[floorKey] ?? null} baseContext={baseContext}
            mirrorSnapshot={msg.hasSandboxHtml && state.streamingMessageId !== msg.id ? mirrorMemo.getForFloor(floorKey, msg.messageId, msg.swipeId, state) : null}
            store={store} admissionStore={admissionStore} bridge={bridge} onFloorViolation={handleFloorViolation}
        />
    );

    return (
        <section className="tt-ns-chat-wrap" aria-label="Chat workspace">
            <BranchDagStrip branchStates={state.branchStates} activeStateId={state.activeStateId} admissionStats={admissionSnapshot.stats} hasMoreBefore={state.hasMoreBefore} startIndex={state.startIndex} totalMessages={state.totalMessages} />
            <div ref={scrollerRef} className="tt-ns-chat-scroller" role="log" aria-label="Chat message stream" aria-live="polite">
                {state.messages.length === 0 ? (
                    <div className="tt-ns-virtual-stage"><div className="tt-ns-card">
                        <h3 className="tt-ns-card-title">No messages in this chat yet</h3>
                        <p className="tt-ns-item-sub" style={{ margin: 0 }}>Send a prompt below or switch characters in the left sidebar to begin.</p>
                    </div></div>
                ) : useFallbackList ? (
                    <div className="tt-ns-virtual-stage" data-tt-virtual-mode="fallback">
                        {state.messages.map((msg) => <div key={`${chatPrefix}:${msg.id}`} className="tt-ns-virtual-row" data-index={msg.messageId} style={{ position: 'relative' }}>{renderCard(msg, `${chatPrefix}:${msg.id}`)}</div>)}
                    </div>
                ) : (
                    <div className="tt-ns-virtual-stage" data-tt-virtual-mode="virtualized" style={{ height: `${virtualSnapshot.totalSize}px` }}>
                        {virtualSnapshot.items.map((vItem) => {
                            const msg = state.messages[vItem.index];
                            return msg ? <div key={`${chatPrefix}:${msg.id}`} ref={virtualStore.measureRow} className="tt-ns-virtual-row" data-index={vItem.index} style={{ transform: `translateY(${vItem.start}px)` }}>{renderCard(msg, `${chatPrefix}:${msg.id}`)}</div> : null;
                        })}
                    </div>
                )}
            </div>
            <ChatComposerDock state={state} store={store} baseContext={baseContext} activeCharacterName={activeCharacterName} />
        </section>
    );
}
