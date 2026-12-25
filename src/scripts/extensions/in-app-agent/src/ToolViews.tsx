import { useEffect, useState } from 'react';
import type { AssistantActions } from './host';
import { CopyButton, Disclosure, ErrorNotice, Icon, formatTick, useNow } from './components';
import { tr, type MessageKey } from './i18n';

export type Part = TauriTavernAgentModelContentPart;
export type Call = Extract<Part, { type: 'toolCall' }>['call'];
export type Result = Extract<Part, { type: 'toolResult' }>['result'];

const toolLabels: Record<string, [MessageKey, MessageKey]> = {
    'extension/in-app-agent:app.evaluate': ['evaluate', 'evaluateHelp'],
    'extension/in-app-agent:app.read_logs': ['logs', 'logsHelp'],
    'extension/in-app-agent:app.snapshot': ['snapshot', 'snapshotHelp'],
    'extension/in-app-agent:app.interact': ['interact', 'interactHelp'],
    'extension/in-app-agent:app.capture': ['capture', 'captureHelp'],
    'builtin:workspace.read_file': ['readFile', 'readFileHelp'],
    'builtin:workspace.write_file': ['writeFile', 'writeFileHelp'],
    'builtin:workspace.list_files': ['listFiles', 'listFilesHelp'],
    'builtin:workspace.search_files': ['searchFiles', 'searchFilesHelp'],
    'builtin:workspace.apply_patch': ['applyPatch', 'applyPatchHelp'],
    'builtin:workspace.shell': ['shell', 'shellHelp'],
};

export function toolName(id: string, fallback?: string) {
    const labels = toolLabels[id];
    return labels ? tr(labels[0]) : fallback || id.replace(/^(builtin:|extension\/)/, '');
}

export function toolDescription(tool: TauriTavernAgentToolCatalogItem) {
    const labels = toolLabels[tool.id];
    return labels ? tr(labels[1]) : tool.description;
}

function record(value: unknown): Record<string, unknown> {
    return typeof value === 'object' && value !== null ? value as Record<string, unknown> : {};
}

function shortText(value: unknown): string | null {
    if (typeof value !== 'string') return null;
    const text = value.replace(/\s+/g, ' ').trim();
    return text || null;
}

const detailKeys = ['command', 'query', 'path', 'url', 'input', 'name', 'code'];
function toolDetail(call: Call): string | null {
    const args = record(call.arguments);
    if (call.toolId === 'extension/in-app-agent:app.read_logs' && Array.isArray(args.levels)) return shortText(args.levels.join(', '));
    for (const key of detailKeys) {
        const candidate = shortText(args[key]);
        if (candidate) return candidate;
    }
    return null;
}

export function responseKey(runId: string, invocationId: string, round: number) {
    return `${runId}:${invocationId}:${round}`;
}

export function messageKey(entry: TauriTavernAgentSessionMessage) {
    return entry.origin ? responseKey(entry.runId, entry.origin.invocationId, entry.origin.round) : `history:${entry.seq}`;
}

function ToolImage({ path, mimeType, sessionId, actions }: { path: string; mimeType: string; sessionId: string; actions: AssistantActions }) {
    const [url, setUrl] = useState<string | null>(null);
    const [error, setError] = useState<unknown>(null);
    useEffect(() => {
        let active = true;
        let objectUrl: string | null = null;
        void actions.readImage(sessionId, { path, mimeType }).then(blob => {
            if (!active) return;
            objectUrl = URL.createObjectURL(blob);
            setUrl(objectUrl);
        }).catch(error => { if (active) setError(error); });
        return () => { active = false; if (objectUrl) URL.revokeObjectURL(objectUrl); };
    }, [sessionId, path, mimeType, actions]);
    return error != null ? <ErrorNotice error={error} /> : url ? <img className="ttia-tool-image" src={url} alt={path} /> : null;
}

export function ToolResult({ result, sessionId, actions, expanded }: { result: Result; sessionId: string; actions: AssistantActions; expanded: boolean }) {
    const [full, setFull] = useState<string | null>(null);
    const [loading, setLoading] = useState(false);
    const [error, setError] = useState<unknown>(null);
    const structured = record(result.structured);
    const path = structured.externalized === true && typeof structured.path === 'string' ? structured.path : null;
    const content = full ?? result.content;
    return <div className="ttia-tool-result">
        <div className="ttia-detail-label">{tr('result')}<CopyButton text={content} copy={actions.copy} /></div>
        <pre>{content}</pre>
        {path && full === null && <button type="button" disabled={loading} onClick={() => {
            setLoading(true); setError(null);
            void actions.readResult(sessionId, path).then(file => setFull(file.text)).catch(setError).finally(() => setLoading(false));
        }}>{loading ? tr('loading') : tr('fullResult')}</button>}
        {expanded && result.images?.map(image => <ToolImage key={image.path} path={image.path} mimeType={image.mimeType} sessionId={sessionId} actions={actions} />)}
        {result.resourceRefs.length > 0 && <div className="ttia-refs">{result.resourceRefs.join('\n')}</div>}
        {error != null && <ErrorNotice error={error} />}
    </div>;
}

export function ToolCall({ call, result, sessionId, runId, origin, events, active, actions }: {
    call: Call; result: Result | undefined; sessionId: string; runId: string; origin: TauriTavernAgentSessionMessage['origin']; events: TauriTavernAgentRunEvent[] | undefined; active: boolean; actions: AssistantActions;
}) {
    const matches = (item: TauriTavernAgentRunEvent, types: string[]) => Boolean(origin && item.runId === runId && types.includes(item.type)
        && record(item.payload).callId === call.callId && record(item.payload).round === origin.round
        && record(item.payload).invocationId === origin.invocationId);
    const event = events?.find(item => matches(item, ['tool_call_completed', 'tool_call_failed']));
    const requested = events?.find(item => matches(item, ['tool_call_requested']));
    const elapsed = record(event?.payload).elapsedMs;
    const failed = result?.isError || event?.type === 'tool_call_failed';
    const done = Boolean(result || event);
    const running = active && !done;
    const startedAt = requested ? Date.parse(requested.timestamp) : NaN;
    const ticking = running && Number.isFinite(startedAt);
    const now = useNow(1000, ticking);
    const stateText = typeof elapsed === 'number' ? `${(elapsed / 1000).toFixed(1)}s`
        : ticking ? formatTick(now - startedAt)
        : tr(done ? (failed ? 'failed' : 'done') : running ? 'working' : 'pending');
    const detail = toolDetail(call);
    const args = typeof call.arguments === 'string' ? call.arguments : JSON.stringify(call.arguments, null, 2);
    const code = record(call.arguments).code;
    return <Disclosure className={`ttia-tool ${failed ? 'has-error' : done ? 'is-done' : running ? 'is-running' : ''}`} label={<>
        <span className="ttia-tile"><Icon name={failed ? 'circle-exclamation' : done ? 'check' : running ? 'circle-notch' : 'minus'} /></span>
        <span className="ttia-tool-name">{toolName(call.toolId)}</span>
        {detail && <span className="ttia-detail-pill" title={detail}>{detail}</span>}
        <span className="ttia-tool-state">{stateText}</span>
    </>}>
        {open => <div className="ttia-tool-detail">
            <div className="ttia-detail-label">{tr(typeof code === 'string' ? 'code' : 'arguments')}
                <CopyButton text={typeof code === 'string' ? code : args} copy={actions.copy} /></div>
            <pre>{typeof code === 'string' ? code : args}</pre>
            {result && <ToolResult result={result} sessionId={sessionId} actions={actions} expanded={open} />}
        </div>}
    </Disclosure>;
}

export function pairToolResults(messages: TauriTavernAgentSessionMessage[]) {
    const results = new Map<string, Result>();
    const calls = new Set<string>();
    const lastCall = new Map<string, string>();
    const paired = new Set<Result>();
    for (const entry of messages) for (const part of entry.message.parts) {
        if (part.type === 'toolCall') {
            const key = `${messageKey(entry)}:${part.call.callId}`;
            calls.add(key); lastCall.set(`${entry.runId}:${part.call.callId}`, key);
        }
        if (part.type === 'toolResult') {
            // Old history has no origin. Its ordered call/result records still
            // associate with the preceding call, never a later reuse of its ID.
            const key = entry.origin ? `${messageKey(entry)}:${part.result.callId}` : lastCall.get(`${entry.runId}:${part.result.callId}`);
            if (key && calls.has(key)) { results.set(key, part.result); paired.add(part.result); }
        }
    }
    return { results, paired };
}
