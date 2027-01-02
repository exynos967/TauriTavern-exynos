import { memo, useCallback, useEffect, useLayoutEffect, useMemo, useRef, useState, type RefObject } from 'react';
import type { AssistantSnapshot } from './controller';
import type { AssistantActions, AssistantController } from './host';
import { CopyButton, Disclosure, ErrorNotice, Icon, Markdown, formatDuration, useNow } from './components';
import { tr } from './i18n';
import { sendFlight, slide } from './motion';
import {
    VIRTUALIZE_RUN_THRESHOLD, capturePagingAnchor, captureVisibleRunAnchor, computeRunWindow, measureTranscriptLayout,
    mergeMeasuredRunHeights, nextViewportOnScroll, restoreVisibleRunAnchor, syncViewportLayout,
    type PagingAnchor, type TranscriptViewport, type VisibleRunAnchor,
} from './transcript-window';
import {
    ToolCall, ToolResult, messageKey, pairToolResults, responseKey, toolDescription, toolName,
    type Call, type Part, type Result,
} from './ToolViews';
import { UserMessage, type MessageBoxes } from './UserMessage';

export { responseKey, toolDescription, toolName };

type RunRecords = {
    runId: string;
    entries: TauriTavernAgentSessionMessage[];
    userEntries: TauriTavernAgentSessionMessage[];
    workEntries: TauriTavernAgentSessionMessage[];
    finalEntry: TauriTavernAgentSessionMessage | null;
    startedAt: number | null;
    endedAt: number | null;
    toolCalls: number;
    results: Map<string, Result>;
    paired: Set<Result>;
};
type CurrentRun = {
    responses: TauriTavernAgentRunLiveResponse[];
    active: boolean;
    events: TauriTavernAgentRunEvent[];
    startedAt: number | null;
    endedAt: number | null;
};
const runTerminalEvents = ['run_completed', 'run_failed', 'run_cancelled', 'run_partial_success'];
function parseTime(value: string): number | null {
    const time = Date.parse(value);
    return Number.isFinite(time) ? time : null;
}
function currentRun(
    run: AssistantSnapshot['run'],
    responses: AssistantSnapshot['responses'],
    events: AssistantSnapshot['events'],
): CurrentRun | undefined {
    if (!run) return undefined;
    const terminalEvent = [...events].reverse().find(item => runTerminalEvents.includes(item.type));
    return {
        responses, active: run.active, events,
        // The run record's creation time; older pages of messages may not be loaded.
        startedAt: run.createdAt ? parseTime(run.createdAt) : null,
        endedAt: terminalEvent ? parseTime(terminalEvent.timestamp) : null,
    };
}
// Calls and their results never cross runs: every pairing key carries the run.
function deriveRun(runId: string, entries: TauriTavernAgentSessionMessage[]): RunRecords {
    const userEntries: TauriTavernAgentSessionMessage[] = [];
    const workEntries: TauriTavernAgentSessionMessage[] = [];
    let finalEntry: TauriTavernAgentSessionMessage | null = null;
    let startedAt: number | null = null;
    let endedAt: number | null = null;
    let toolCalls = 0;
    for (const entry of entries) {
        const at = parseTime(entry.createdAt);
        if (at !== null) {
            startedAt ??= at;
            endedAt = at;
        }
        const { message } = entry;
        if (entry.compaction) { workEntries.push(entry); continue; }
        if (message.role === 'user') { userEntries.push(entry); continue; }
        toolCalls += message.parts.filter(part => part.type === 'toolCall').length;
        if (message.role === 'assistant' && entry === entries.at(-1) && !message.parts.some(part => part.type === 'toolCall')) {
            finalEntry = entry;
        } else {
            workEntries.push(entry);
        }
    }
    return { runId, entries, userEntries, workEntries, finalEntry, startedAt, endedAt, toolCalls, ...pairToolResults(entries) };
}
// Held records never change, so a run whose records are the same objects keeps its previous derivation.
function createRunDerivation() {
    let runs: RunRecords[] = [];
    return (messages: TauriTavernAgentSessionMessage[]): RunRecords[] => {
        const held = new Map(runs.map(run => [run.runId, run]));
        const groups: TauriTavernAgentSessionMessage[][] = [];
        for (const entry of messages) {
            const group = groups.at(-1);
            if (group?.[0]?.runId === entry.runId) group.push(entry); else groups.push([entry]);
        }
        runs = groups.map(entries => {
            const previous = held.get(entries[0]!.runId);
            return previous?.entries.length === entries.length && previous.entries.every((entry, index) => entry === entries[index])
                ? previous : deriveRun(entries[0]!.runId, entries);
        });
        return runs;
    };
}

function RunBar({ active, startedAt, endedAt, toolCalls, expanded, onToggle }: {
    active: boolean; startedAt: number | null; endedAt: number | null; toolCalls: number; expanded: boolean; onToggle: () => void;
}) {
    const ticking = active && startedAt !== null;
    const now = useNow(1000, ticking);
    const durationMs = startedAt !== null ? Math.max(0, (active ? now : endedAt ?? startedAt) - startedAt) : null;
    const parts: string[] = [];
    if (durationMs !== null) parts.push(tr('workedFor', { duration: formatDuration(durationMs) }));
    if (toolCalls > 0) parts.push(tr('calls', { count: toolCalls }));
    return <button type="button" className={`ttia-run-bar${active ? ' is-active' : ''}`} aria-expanded={expanded} data-assistant-disclosure onClick={onToggle}>
        <Icon name="chevron-right" /><span>{parts.length > 0 ? parts.join(' · ') : tr('working')}</span><span className="ttia-run-line" />
    </button>;
}

// Props stay identical while a row is unchanged.
const AssistantMessage = memo(function AssistantMessage({ parts, hideReasoning = false, results, sessionId, runId, origin, scope, events, active, finalSeq, streaming = false, controller, actions }: {
    parts: Part[]; hideReasoning?: boolean; results: Map<string, Result>; sessionId: string; runId: string; origin: TauriTavernAgentSessionMessage['origin']; scope: string;
    events: TauriTavernAgentRunEvent[] | undefined; active: boolean; finalSeq?: number | undefined; streaming?: boolean; controller: AssistantController; actions: AssistantActions;
}) {
    const text = parts.filter(part => part.type === 'text').map(part => part.text).join('\n');
    // Stored part order is provider data; reasoning has a fixed place in the UI.
    const displayParts = [...(hideReasoning ? [] : parts.filter(part => part.type === 'reasoning')), ...parts.filter(part => part.type !== 'reasoning')];
    const lastTextIndex = displayParts.reduce((last, part, index) => part.type === 'text' ? index : last, -1);
    return <article className="ttia-reply">
        {displayParts.map((part, index) => {
            if (part.type === 'text') return <Markdown key={index} text={part.text} actions={actions} streaming={streaming && index === lastTextIndex} />;
            if (part.type === 'reasoning') return part.text ? <Disclosure key={index} className="ttia-reasoning"
                label={streaming ? <span className="ttia-shimmer">{tr('thinking')}</span> : tr('reasoning')}>
                <Markdown text={part.text} actions={actions} /></Disclosure> : null;
            if (part.type === 'toolCall') {
                if (displayParts[index - 1]?.type === 'toolCall') return null;
                const calls: Call[] = [];
                for (const item of displayParts.slice(index)) {
                    if (item.type !== 'toolCall') break;
                    calls.push(item.call);
                }
                const tools = calls.map(call => <ToolCall key={call.callId} call={call} result={results.get(`${scope}:${call.callId}`)}
                    sessionId={sessionId} runId={runId} origin={origin} events={events} active={active} actions={actions} />);
                const failed = calls.filter(call => results.get(`${scope}:${call.callId}`)?.isError).length;
                return calls.length > 1 ? <Disclosure key={index} className="ttia-tools" label={<>
                    <span>{tr('calls', { count: calls.length })}</span>{failed > 0 && <span className="ttia-danger">{tr('toolFailed', { count: failed })}</span>}
                </>}>{tools}</Disclosure> : tools;
            }
            if (part.type === 'toolResult') return null;
            return <p className="ttia-muted" key={index}>{tr('unsupported')}</p>;
        })}
        {finalSeq !== undefined && !active && <div className="ttia-message-actions">
            {text && <CopyButton text={text} copy={actions.copy} />}
            <button type="button" className="ttia-icon-button" aria-label={tr('forkHere')} title={tr('forkHere')}
                onClick={() => { void controller.forkSession(sessionId, finalSeq + 1).catch(() => { /* The controller reports the failure. */ }); }}><Icon name="code-branch" /></button>
        </div>}
    </article>;
});

// Only the current run receives `current`; any other run renders again only when its records or expansion change.
const RunView = memo(function RunView({ run, current, expanded, onToggle, editing, dimmed, onEdit, previousBoxes, initialSeq, sessionId, modelReady, controller, actions }: {
    run: RunRecords; current: CurrentRun | undefined; expanded: boolean; onToggle: (runId: string, expanded: boolean) => void;
    editing: boolean; dimmed: boolean; onEdit: (runId: string | null) => void; previousBoxes: RefObject<MessageBoxes>; initialSeq: number;
    sessionId: string; modelReady: boolean; controller: AssistantController; actions: AssistantActions;
}) {
    const active = Boolean(current?.active);
    const responses = current?.responses ?? [];
    const renderEntry = (entry: TauriTavernAgentSessionMessage, collapseContent = false) => {
        const { message } = entry;
        if (entry.compaction) {
            const summary = message.parts[1] as Extract<Part, { type: 'text' }>;
            const locale = document.documentElement.lang || undefined;
            return <div key={entry.seq} data-message-seq={entry.seq} data-new={entry.seq > initialSeq}>
                <Disclosure label={<>{tr('contextCompacted')} <span className="ttia-muted">{tr('compactionTokens', {
                    before: entry.compaction.tokensBefore.toLocaleString(locale), after: entry.compaction.tokensAfter.toLocaleString(locale),
                })}</span></>}>
                    <Markdown text={summary.text} actions={actions} />
                </Disclosure>
            </div>;
        }
        if (message.role === 'user') return <UserMessage key={entry.seq} entry={entry} isNew={entry.seq > initialSeq} modelReady={modelReady}
            controller={controller} actions={actions} previousBoxes={previousBoxes} editing={editing} onEditingChange={editing => onEdit(editing ? run.runId : null)} />;
        if (message.role === 'tool') {
            const orphaned = message.parts.filter(part => part.type === 'toolResult' && !run.paired.has(part.result));
            return orphaned.length ? <div key={entry.seq} data-message-seq={entry.seq}>{orphaned.map((part, index) => part.type === 'toolResult'
                ? <Disclosure key={index} label={tr('missingCall')}>{open => <ToolResult result={part.result} sessionId={sessionId} actions={actions} expanded={open} />}</Disclosure> : null)}</div> : null;
        }
        const key = messageKey(entry);
        return <div key={key} data-message-seq={entry.seq} data-new={entry.seq > initialSeq}><AssistantMessage parts={message.parts} hideReasoning={collapseContent} results={run.results}
            finalSeq={entry === run.finalEntry ? entry.seq : undefined} sessionId={sessionId} runId={entry.runId} scope={key} origin={entry.origin} events={current?.events} active={active}
            controller={controller} actions={actions} /></div>;
    };
    const renderResponse = (response: TauriTavernAgentRunLiveResponse, streaming: boolean, collapseContent = false) => <div key={responseKey(run.runId, response.invocationId, response.round)} data-new>
        <AssistantMessage parts={[...(response.reasoning ? [{ type: 'reasoning' as const, text: response.reasoning, provider_metadata: null }] : []),
            ...(response.text ? [{ type: 'text' as const, text: response.text }] : [])]}
        hideReasoning={collapseContent} results={run.results} sessionId={sessionId} runId={run.runId} scope={responseKey(run.runId, response.invocationId, response.round)} origin={response}
        events={current?.events} active streaming={streaming} controller={controller} actions={actions} />
    </div>;
    const workResponses = responses.slice(0, -1);
    const finalResponse = responses.at(-1);
    const hasWork = run.workEntries.length > 0 || workResponses.length > 0;
    const firstWork = run.workEntries[0];
    const workContent = expanded
        ? [...run.workEntries.map(entry => renderEntry(entry)), ...workResponses.map(response => renderResponse(response, false))]
        : (firstWork ? <div data-message-seq={firstWork.seq} /> : null);
    const hasReasoning = run.finalEntry?.message.parts.some(part => part.type === 'reasoning' && part.text) || Boolean(finalResponse?.reasoning);
    const showBar = hasWork || hasReasoning || (active && run.userEntries.length > 0);
    return <div className={`ttia-run${editing ? ' is-editing' : ''}${dimmed ? ' is-after-editing' : ''}`} data-run-id={run.runId}>
        {run.userEntries.map(entry => renderEntry(entry))}
        {showBar && <RunBar active={active} startedAt={current?.startedAt ?? run.startedAt} endedAt={current?.endedAt ?? run.endedAt} toolCalls={run.toolCalls}
            expanded={expanded} onToggle={() => onToggle(run.runId, expanded)} />}
        {hasWork && <div className={`ttia-run-work${expanded ? ' is-open' : ''}`} inert={!expanded} aria-hidden={!expanded}><div>{workContent}</div></div>}
        {run.finalEntry && renderEntry(run.finalEntry, !expanded)}
        {finalResponse && renderResponse(finalResponse, true, !expanded)}
    </div>;
});

export function Transcript({ snapshot, modelReady, controller, actions, composer, visible }: {
    snapshot: AssistantSnapshot; modelReady: boolean; controller: AssistantController; actions: AssistantActions;
    composer: RefObject<HTMLTextAreaElement | null>; visible: boolean;
}) {
    const scroller = useRef<HTMLDivElement>(null);
    const list = useRef<HTMLDivElement>(null);
    const following = useRef(true);
    const [away, setAway] = useState(false);
    const [loadingOlder, setLoadingOlder] = useState(false);
    const [pageError, setPageError] = useState<unknown>(null);
    const [linkError, setLinkError] = useState<unknown>(null);
    const [initialSeq] = useState(() => snapshot.messages.at(-1)?.seq ?? 0);
    const lastRunId = useRef(snapshot.messages.at(-1)?.runId);
    const anchor = useRef<PagingAnchor | null>(null);
    const scrollAnchor = useRef<VisibleRunAnchor | null>(null);
    const expectedAdjustedScrollTop = useRef<number | null>(null);
    const [expandOverride, setExpandOverride] = useState<ReadonlyMap<string, boolean>>(new Map());
    const [editingRunId, setEditingRunId] = useState<string | null>(null);
    const previousBoxes = useRef<MessageBoxes>(new Map());
    const pendingFlight = useRef<{ seq: number; wasFollowing: boolean } | null>(null);
    const [runHeights, setRunHeights] = useState<ReadonlyMap<string, number>>(() => new Map());
    const [viewport, setViewport] = useState<TranscriptViewport>({ scrollTop: 0, viewportHeight: 600, gapPx: 0, leadingOffsetPx: 0, pinnedToBottom: true, anchorRunId: null });
    const layoutRef = useRef({ viewport, runHeights });
    const toggle = useCallback((runId: string, expanded: boolean) => setExpandOverride(prev => new Map(prev).set(runId, !expanded)), []);
    const derive = useMemo(() => createRunDerivation(), []);
    const held = useMemo(() => derive(snapshot.messages), [derive, snapshot.messages]);
    const { sessionId } = snapshot;
    // A send whose receipt was lost shows its message, but its text stays in the composer.
    const sending = snapshot.startingSessionId === sessionId && snapshot.draft === '';
    const current = useMemo(
        () => currentRun(snapshot.run, snapshot.responses, snapshot.events),
        [snapshot.run, snapshot.responses, snapshot.events],
    );
    const currentId = snapshot.run?.runId;
    // A run that has saved nothing yet shows while it has live responses.
    const runs = useMemo(
        () => (currentId && held.at(-1)?.runId !== currentId && snapshot.responses.length ? [...held, deriveRun(currentId, [])] : held),
        [currentId, held, snapshot.responses.length],
    );
    const editingIndex = useMemo(
        () => (editingRunId ? runs.findIndex(run => run.runId === editingRunId) : -1),
        [runs, editingRunId],
    );
    const runIds = useMemo(() => runs.map(run => run.runId), [runs]);
    const windowSlice = useMemo(() => computeRunWindow(runIds, runHeights, viewport), [runIds, runHeights, viewport]);
    const visibleRuns = useMemo(() => runs.slice(windowSlice.start, windowSlice.end), [runs, windowSlice.start, windowSlice.end]);
    useEffect(() => {
        const root = scroller.current;
        const content = list.current;
        if (!root || !content || !visible) return;
        let frame = 0, lastContentHeight = -1, lastRootHeight = -1;
        const observer = new ResizeObserver((entries) => {
            let sizeChanged = false;
            for (const entry of entries) {
                const h = entry.borderBoxSize?.[0]?.blockSize ?? entry.contentRect.height;
                if (entry.target === content) {
                    if (lastContentHeight !== -1 && Math.abs(h - lastContentHeight) > 0.5) sizeChanged = true;
                    lastContentHeight = h;
                } else if (entry.target === root) {
                    if (lastRootHeight !== -1 && Math.abs(h - lastRootHeight) > 0.5) sizeChanged = true;
                    lastRootHeight = h;
                }
            }
            if (runs.length > VIRTUALIZE_RUN_THRESHOLD) {
                const { viewport: prevVp, runHeights: prevHeights } = layoutRef.current;
                const nextVp = syncViewportLayout(root, prevVp), nextHeights = mergeMeasuredRunHeights(root, prevHeights);
                if (nextVp !== prevVp || nextHeights !== prevHeights) {
                    if (!following.current && !anchor.current && !scrollAnchor.current) scrollAnchor.current = captureVisibleRunAnchor(root);
                    if (nextVp !== prevVp) setViewport(prev => prev === prevVp ? nextVp : syncViewportLayout(root, prev));
                    if (nextHeights !== prevHeights) setRunHeights(prev => prev === prevHeights ? nextHeights : mergeMeasuredRunHeights(root, prev));
                }
            }
            if (!sizeChanged || !following.current || frame) return;
            frame = requestAnimationFrame(() => { frame = 0; if (following.current) root.scrollTop = 16_000_000; });
        });
        observer.observe(content); observer.observe(root);
        return () => { if (frame) cancelAnimationFrame(frame); observer.disconnect(); };
    }, [visible, runs.length]);
    useLayoutEffect(() => {
        const root = scroller.current;
        if (!root || !visible) return;
        // A sent message opens the last Run; an edited one takes over an earlier seq.
        const runId = snapshot.messages.at(-1)?.runId;
        const sent = runId === lastRunId.current ? undefined
            : snapshot.messages.find(entry => entry.runId === runId && !entry.compaction && entry.message.role === 'user');
        lastRunId.current = runId;
        if (sent) {
            const wasFollowing = following.current;
            const bubble = root.querySelector<HTMLElement>(`[data-message-seq="${sent.seq}"] > .ttia-user-text`);
            const editorBox = previousBoxes.current.get(sent.seq);
            if (bubble && list.current) {
                pendingFlight.current = null;
                const start = root.scrollTop;
                root.scrollTop = root.scrollHeight;
                if (editorBox) slide(list.current, editorBox.top - bubble.getBoundingClientRect().top);
                else if (sending && composer.current && bubble.offsetHeight <= root.clientHeight) {
                    sendFlight({ stage: root.parentElement!, list: list.current, bubble, field: composer.current, rise: wasFollowing ? root.scrollTop - start : 0 });
                }
            } else if (!editorBox && sending && composer.current) {
                // Virtualized tail not mounted yet (reader scrolled above window); fly once pinnedToBottom mounts it.
                pendingFlight.current = { seq: sent.seq, wasFollowing };
            }
            following.current = true; scrollAnchor.current = null; setAway(false); setEditingRunId(null);
            setViewport(prev => prev.pinnedToBottom && prev.anchorRunId === null ? prev : { ...prev, pinnedToBottom: true, anchorRunId: null });
        } else if (pendingFlight.current && windowSlice.end === runs.length) {
            const pending = pendingFlight.current;
            pendingFlight.current = null;
            const bubble = root.querySelector<HTMLElement>(`[data-message-seq="${pending.seq}"] > .ttia-user-text`);
            if (bubble && list.current && sending && composer.current && bubble.offsetHeight <= root.clientHeight) {
                const start = root.scrollTop;
                root.scrollTop = root.scrollHeight;
                sendFlight({ stage: root.parentElement!, list: list.current, bubble, field: composer.current, rise: pending.wasFollowing ? root.scrollTop - start : 0 });
            }
        }
        if (anchor.current && (snapshot.messages[0]?.seq ?? Infinity) < anchor.current.firstSeq) {
            const item = root.querySelector<HTMLElement>(`[data-message-seq="${anchor.current.seq}"]`);
            if (item) {
                root.scrollTop += item.getBoundingClientRect().top - root.getBoundingClientRect().top - anchor.current.offset;
                expectedAdjustedScrollTop.current = root.scrollTop;
            }
            anchor.current = null; scrollAnchor.current = null;
        } else if (!anchor.current && following.current && (snapshot.messages.length > 0 || snapshot.responses.length > 0)) {
            scrollAnchor.current = null;
            // Pure scrollTop write avoids synchronous style/layout reflow; browser clamps to max scroll offset.
            root.scrollTop = 16_000_000;
        } else if (!anchor.current && scrollAnchor.current) {
            const saved = scrollAnchor.current; scrollAnchor.current = null;
            if (restoreVisibleRunAnchor(root, saved)) expectedAdjustedScrollTop.current = root.scrollTop;
        }
    }, [snapshot.messages, snapshot.responses, sending, composer, visible, runs.length, windowSlice.start, windowSlice.end, windowSlice.topSpacer, windowSlice.bottomSpacer]);
    useLayoutEffect(() => { previousBoxes.current.clear(); });
    useLayoutEffect(() => {
        layoutRef.current = { viewport, runHeights };
        if (!scrollAnchor.current || anchor.current) return;
        const root = scroller.current, saved = scrollAnchor.current; scrollAnchor.current = null;
        if (root && visible && !following.current && restoreVisibleRunAnchor(root, saved)) expectedAdjustedScrollTop.current = root.scrollTop;
    }, [viewport, runHeights, visible]);
    async function loadOlder() {
        const root = scroller.current;
        const captured = root ? capturePagingAnchor(root, snapshot.messages[0]?.seq ?? 0) : null;
        if (captured) { anchor.current = captured; scrollAnchor.current = null; }
        following.current = false; setLoadingOlder(true); setPageError(null);
        const layout = root ? measureTranscriptLayout(root) : { gapPx: 0, leadingOffsetPx: 0 };
        setViewport(prev => ({
            scrollTop: root?.scrollTop ?? prev.scrollTop, viewportHeight: root?.clientHeight || prev.viewportHeight,
            gapPx: layout.gapPx || prev.gapPx, leadingOffsetPx: layout.leadingOffsetPx,
            pinnedToBottom: false, anchorRunId: captured?.runId ?? null,
        }));
        try { await controller.loadOlder(); } catch (error) { anchor.current = null; setPageError(error); }
        finally { setLoadingOlder(false); }
    }
    return <div className="ttia-history-wrap">
        <div className="ttia-history" ref={scroller} role="region" aria-label={tr('conversation')}
            onClickCapture={event => {
                if (!(event.target instanceof Element)) return;
                if (event.target.closest('[data-assistant-disclosure]')) {
                    following.current = false; setAway(true);
                    return;
                }
                const anchorEl = event.target.closest<HTMLAnchorElement>('.ttia-markdown a[href]');
                if (anchorEl) {
                    event.preventDefault();
                    setLinkError(null);
                    void actions.openLink(anchorEl.href).catch(setLinkError);
                }
            }} onScroll={() => {
                const root = scroller.current;
                if (!root) return;
                if (expectedAdjustedScrollTop.current !== null) {
                    const expected = expectedAdjustedScrollTop.current;
                    expectedAdjustedScrollTop.current = null;
                    if (Math.abs(root.scrollTop - expected) < 0.5) return;
                }
                const nextFollowing = root.scrollHeight - root.clientHeight - root.scrollTop < 40;
                following.current = nextFollowing; scrollAnchor.current = null;
                setAway(prev => prev === !nextFollowing ? prev : !nextFollowing);
                if (runs.length > VIRTUALIZE_RUN_THRESHOLD) {
                    const nextViewport = nextViewportOnScroll(root, runIds, runHeights, viewport, windowSlice, nextFollowing);
                    if (nextViewport) {
                        if (!nextFollowing) scrollAnchor.current = captureVisibleRunAnchor(root);
                        setViewport(nextViewport);
                    }
                }
            }}>
            <div className="ttia-history-content"><div className="ttia-messages" ref={list}>
                {snapshot.nextBeforeSeq !== null && <button type="button" className="ttia-older" disabled={loadingOlder || snapshot.busy}
                    onClick={() => { void loadOlder(); }}>{loadingOlder ? tr('loading') : tr('older')}</button>}
                {pageError != null && <ErrorNotice error={pageError} retry={() => { void loadOlder(); }} />}
                {linkError != null && <ErrorNotice error={linkError} />}
                {sessionId !== null && windowSlice.hasTopSpacer && <div className="ttia-virtual-spacer" aria-hidden="true" style={{ height: `${windowSlice.topSpacer}px`, flexShrink: 0 }} />}
                {sessionId !== null && visibleRuns.map((run, localIndex) => {
                    const index = windowSlice.start + localIndex;
                    const isCurrent = run.runId === currentId;
                    return <RunView key={run.runId} run={run} current={isCurrent ? current : undefined} initialSeq={initialSeq}
                        sessionId={sessionId} modelReady={modelReady} controller={controller} actions={actions} onToggle={toggle}
                        editing={run.runId === editingRunId} dimmed={editingIndex !== -1 && index > editingIndex} onEdit={setEditingRunId} previousBoxes={previousBoxes}
                        expanded={expandOverride.get(run.runId) ?? ((isCurrent && Boolean(current?.active)) || index === runs.length - 1)} />;
                })}
                {sessionId !== null && windowSlice.hasBottomSpacer && <div className="ttia-virtual-spacer" aria-hidden="true" style={{ height: `${windowSlice.bottomSpacer}px`, flexShrink: 0 }} />}
            </div></div>
        </div>
        {away && <button type="button" className="ttia-latest" onClick={() => {
            following.current = true; scrollAnchor.current = null; setAway(false);
            setViewport(prev => ({ ...prev, pinnedToBottom: true, anchorRunId: null }));
            scroller.current?.scrollTo({ top: scroller.current.scrollHeight, behavior: 'smooth' });
        }}><Icon name="arrow-down" />{tr('latest')}</button>}
    </div>;
}
