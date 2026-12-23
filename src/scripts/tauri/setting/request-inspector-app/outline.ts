import type {
    ExchangeView,
    PromptProvenance,
    TemplateExecutionTrace,
    Translate,
    WorldInfoRetrievalTrace,
} from './RequestInspectorContract';
import type { DiffLine, TextRange } from './text-diff';
import { fill, firstLine, formatCount } from './format';
import {
    type Context,
    SYSTEM_MESSAGE,
    buildMessage,
    emptyRow,
    indexProvenancePieces,
} from './outline-message';
import { formatProvenancePieceName, segmentLabel, summarizeWorldInfoTrace } from './source-names';

export type Tone = 'system' | 'user' | 'assistant' | 'tool';

/** A name shown inside a row's text, where an attached entry starts. */
export type TextLabel = { offset: number; name: string };

export type ValueChange = { kind: 'added' } | { kind: 'removed' } | { kind: 'changed'; before: unknown };

export type TableEntry = { key: string; value: unknown; change: ValueChange | null };

export type RowBody =
    | { kind: 'text'; text: string; labels: TextLabel[] }
    | { kind: 'json'; value: unknown }
    | { kind: 'table'; entries: TableEntry[] }
    | { kind: 'tool'; description: string; schema: unknown }
    | { kind: 'rows'; rows: OutlineRow[] }
    | { kind: 'worldinfo_trace'; trace: WorldInfoRetrievalTrace }
    | { kind: 'diff'; lines: DiffLine[] };

/** Offsets into the row's `lead`: the mark holds only while that lead does. */
export type LeadMark = TextRange & { op: 'added' | 'removed' };

export type RowChange =
    | { kind: 'added' }
    | { kind: 'removed' }
    | { kind: 'changed'; added: number; removed: number; mark: LeadMark | null };

/** `key` names a provenance piece, not a row: the text and the tool calls of one chat record share it. */
export type RowOrigin = { chat: boolean; key: string | null };

/** One line of the outline: something with a name that can be opened. */
export type OutlineRow = {
    id: string;
    name: string;
    note: string;
    lead: string;
    /** The lead is code, not prose. */
    code: boolean;
    body: RowBody | null;
    tokens: number | null;
    /** JSON Pointer of the part in the request or response body. */
    path: string | null;
    tags: string[];
    /** Open before the reader touches it. */
    open: boolean;
    origin: RowOrigin | null;
    change: RowChange | null;
};

export type OutlineMessage = {
    id: string;
    role: string;
    tone: Tone;
    note: string;
    tokens: number | null;
    path: string | null;
    rows: OutlineRow[];
    /** Part of the conversation, as opposed to a prompt placed by the compiler. */
    dialogue: boolean;
    chatIds: number[];
};

export type OutlineFold = {
    id: string;
    label: string;
    note: string;
    tokens: number | null;
    messages: OutlineMessage[];
    change: 'same' | 'added' | 'removed' | null;
};

export type OutlineItem =
    | { kind: 'message'; message: OutlineMessage }
    | { kind: 'fold'; fold: OutlineFold };

export type Outline = {
    /** Parameters, tool definitions, and Rust-native Provenance / WorldInfo / Template traces. */
    head: OutlineRow[];
    items: OutlineItem[];
    response: { finishReason: string | null; messages: OutlineMessage[] } | null;
    tokens: number | null;
    messageCount: number;
    /** The largest row, which the size bars are drawn against. */
    scale: number;
};

export const FOLD_OVER = 6;
const FOLD_KEEP = 2;
const HEAD_PARAMETERS = 4;

export function buildOutline(
    view: ExchangeView,
    provenance: PromptProvenance | null,
    tr: Translate,
): Outline {
    const { request, response } = view;
    const context: Context = {
        tr,
        provenance,
        piecesByMessage: indexProvenancePieces(request.system.length > 0, provenance),
        toolNames: toolNames(view),
    };

    const messages: OutlineMessage[] = [];
    if (request.system.length > 0) {
        messages.push(buildMessage(context, 'request', SYSTEM_MESSAGE, {
            role: 'system',
            parts: request.system,
            ...(request.systemPath === undefined ? {} : { path: request.systemPath }),
        }, request.systemField ?? ''));
    }
    request.messages.forEach((message, index) => {
        messages.push(buildMessage(context, 'request', index, message, ''));
    });

    const items = foldDialogue(messages, context);
    const answers = (response?.candidates ?? []).map((candidate, index) => buildMessage(
        context,
        'response',
        index,
        candidate,
        response && response.candidates.length > 1 ? `#${index + 1}` : '',
    ));

    const head = [
        parametersRow(view, tr),
        toolsRow(view, tr),
        provenance ? provenanceRow(provenance, tr) : null,
        provenance?.worldInfoTrace ? worldInfoTraceRow(provenance.worldInfoTrace, tr) : null,
        provenance?.templateTrace ? templateTraceRow(provenance.templateTrace, tr) : null,
    ].filter((row): row is OutlineRow => row !== null);

    const sizes = [
        ...messages.flatMap(message => message.rows.map(row => row.tokens)),
        ...items.map(item => item.kind === 'fold' ? item.fold.tokens : null),
    ];
    return {
        head,
        items,
        response: response ? { finishReason: response.finishReason ?? null, messages: answers } : null,
        tokens: provenance ? provenance.totalTokens : null,
        messageCount: messages.length,
        scale: Math.max(1, ...sizes.map(size => size ?? 0)),
    };
}

function provenanceRow(provenance: PromptProvenance, tr: Translate): OutlineRow | null {
    if (provenance.pieces.length === 0) {
        return null;
    }
    const lead = [
        `${segmentLabel('static_prefix', tr)} ${formatCount(provenance.staticPrefixTokens)}`,
        `${segmentLabel('history', tr)} ${formatCount(provenance.historyTokens)}`,
        `${segmentLabel('ephemeral_tail', tr)} ${formatCount(provenance.ephemeralTailTokens)}`,
    ].join(' · ');

    const rows: OutlineRow[] = provenance.pieces.map((piece, index) => {
        const { name, note } = formatProvenancePieceName(piece, tr);
        return {
            ...emptyRow(`provenance.${index}`, null),
            name,
            note,
            lead: piece.identifier,
            tokens: piece.tokens,
            tags: piece.cachePinned ? [tr('Cache pinned')] : [],
            body: {
                kind: 'table',
                entries: [
                    { key: tr('Segment'), value: piece.segment, change: null },
                    { key: tr('Source'), value: piece.sourceKind, change: null },
                    { key: tr('Identifier'), value: piece.identifier, change: null },
                    { key: tr('Tokens'), value: piece.tokens, change: null },
                    { key: tr('Cache pinned'), value: piece.cachePinned, change: null },
                    ...(piece.messageIndex !== undefined && piece.messageIndex !== null
                        ? [{ key: tr('Message index'), value: piece.messageIndex, change: null }]
                        : []),
                ],
            },
        };
    });

    return {
        ...emptyRow('provenance', null),
        name: fill(tr('Provenance {count}'), { count: provenance.pieces.length }),
        lead,
        tokens: provenance.totalTokens,
        body: { kind: 'rows', rows },
    };
}

function worldInfoTraceRow(trace: WorldInfoRetrievalTrace, tr: Translate): OutlineRow | null {
    const entries = trace.entries ?? [];
    const hasEntries = entries.length > 0;
    const hasDiagnostics = (trace.diagnostics?.length ?? 0) > 0;
    const hasPools = trace.pools != null && (
        trace.pools.localConstantTokens > 0
        || trace.pools.globalConstantTokens > 0
        || trace.pools.volatileConstantTokens > 0
        || trace.pools.localDynamicTokens > 0
        || trace.pools.globalDynamicTokens > 0
        || trace.pools.outletTokens > 0
    );
    if (!hasEntries && trace.l0Tokens === 0 && trace.usedTokens === 0 && !hasDiagnostics && !hasPools) {
        return null;
    }

    const summary = summarizeWorldInfoTrace(trace);
    const leadParts = [
        fill(tr('{used} / {budget} tokens'), {
            used: formatCount(trace.usedTokens),
            budget: formatCount(trace.effectiveTokenBudget),
        }),
        ...(hasEntries || summary.admittedCount > 0
            ? [fill(tr('{count} injected'), { count: formatCount(summary.admittedCount) })]
            : []),
        ...(summary.droppedCount > 0
            ? [fill(tr('{count} dropped'), { count: formatCount(summary.droppedCount) })]
            : []),
        ...(summary.volatileCount > 0
            ? [fill(tr('{count} KV isolated'), { count: formatCount(summary.volatileCount) })]
            : []),
        ...(summary.ejsRollbackCount > 0
            ? [fill(tr('{count} EJS rolled back'), { count: formatCount(summary.ejsRollbackCount) })]
            : []),
        ...(trace.l0Tokens > 0
            ? [fill(tr('L0 {count}'), { count: formatCount(trace.l0Tokens) })]
            : []),
    ];
    const tags = [
        ...(summary.droppedCount > 0
            ? [fill(tr('{count} dropped'), { count: formatCount(summary.droppedCount) })]
            : []),
        ...(summary.ejsRollbackCount > 0
            ? [fill(tr('{count} EJS rolled back'), { count: formatCount(summary.ejsRollbackCount) })]
            : []),
    ];

    return {
        ...emptyRow('worldinfo_trace', null),
        name: hasEntries
            ? fill(tr('WorldInfo retrieval {count}'), { count: entries.length })
            : tr('WorldInfo retrieval'),
        lead: leadParts.join(' · '),
        tokens: trace.usedTokens,
        tags,
        body: { kind: 'worldinfo_trace', trace },
    };
}

function templateTraceRow(trace: TemplateExecutionTrace, tr: Translate): OutlineRow | null {
    const mutations = trace.mutations ?? [];
    const errors = trace.errors ?? [];
    if (mutations.length === 0 && errors.length === 0 && trace.durationMs === 0) {
        return null;
    }
    const mutationRows: OutlineRow[] = mutations.map((mutation, index) => {
        const before = mutation.previousValue === undefined ? '∅' : JSON.stringify(mutation.previousValue);
        const after = mutation.nextValue === undefined ? '∅' : JSON.stringify(mutation.nextValue);
        return {
            ...emptyRow(`template.mutation.${index}`, null),
            name: `[${mutation.scope}] ${mutation.key}`,
            note: mutation.source ?? '',
            lead: `${before} → ${after}`,
            code: true,
            body: {
                kind: 'table',
                entries: [
                    { key: tr('Scope'), value: mutation.scope, change: null },
                    { key: tr('Key'), value: mutation.key, change: null },
                    { key: tr('Previous'), value: mutation.previousValue ?? null, change: null },
                    { key: tr('Next'), value: mutation.nextValue ?? null, change: null },
                    ...(mutation.source ? [{ key: tr('Source'), value: mutation.source, change: null }] : []),
                ],
            },
        };
    });
    const errorRows: OutlineRow[] = errors.map((message, index) => ({
        ...emptyRow(`template.error.${index}`, null),
        name: tr('Template error'),
        lead: firstLine(message),
        tags: [tr('Error')],
        body: { kind: 'text', text: message, labels: [] },
    }));

    const rows = [...errorRows, ...mutationRows];
    return {
        ...emptyRow('template_trace', null),
        name: tr('Template execution'),
        lead: [
            `${formatCount(trace.durationMs)} ms`,
            fill(tr('{count} variable mutations'), { count: mutations.length }),
            ...(errors.length > 0 ? [fill(tr('{count} errors'), { count: errors.length })] : []),
        ].join(' · '),
        tags: errors.length > 0 ? [tr('Error')] : [],
        body: rows.length > 0 ? { kind: 'rows', rows } : null,
    };
}

function foldDialogue(messages: OutlineMessage[], context: Context): OutlineItem[] {
    const items: OutlineItem[] = [];
    let run: OutlineMessage[] = [];
    const flush = () => {
        const folded = run.length > FOLD_OVER ? run.slice(0, -FOLD_KEEP) : [];
        if (folded.length > 0) {
            items.push({ kind: 'fold', fold: makeFold(folded, context) });
        }
        items.push(...run.slice(folded.length).map(message => ({ kind: 'message' as const, message })));
        run = [];
    };
    for (const message of messages) {
        if (message.dialogue) {
            run.push(message);
        } else {
            flush();
            items.push({ kind: 'message', message });
        }
    }
    flush();
    return items;
}

function makeFold(messages: OutlineMessage[], { tr }: Context): OutlineFold {
    const count = fill(tr('{count} messages'), { count: messages.length });
    const chatIds = messages.flatMap(message => message.chatIds);
    const sizes = messages.flatMap(message => message.tokens ?? []);
    return {
        id: `fold:${messages[0]?.id ?? ''}`,
        label: chatIds.length > 0
            ? fill(tr('Chat #{from}–#{to}'), { from: Math.min(...chatIds), to: Math.max(...chatIds) })
            : count,
        note: chatIds.length > 0 ? count : '',
        tokens: sizes.length > 0 ? sizes.reduce((sum, value) => sum + value, 0) : null,
        messages,
        change: null,
    };
}

function parametersRow({ request }: ExchangeView, tr: Translate): OutlineRow | null {
    const entries: TableEntry[] = [
        ...request.parameters.map(({ key, value }) => ({ key, value, change: null })),
        ...(request.toolChoice === undefined ? [] : [{ key: tr('Tool choice'), value: request.toolChoice, change: null }]),
    ];
    if (entries.length === 0) {
        return null;
    }
    return {
        ...emptyRow('parameters', null),
        name: tr('Parameters'),
        lead: firstLine(entries
            .filter(({ value }) => value === null || typeof value !== 'object')
            .slice(0, HEAD_PARAMETERS)
            .map(({ key, value }) => `${key} ${String(value)}`)
            .join(' · ')),
        body: { kind: 'table', entries },
    };
}

function toolsRow({ request }: ExchangeView, tr: Translate): OutlineRow | null {
    if (request.tools.length === 0) {
        return null;
    }
    return {
        ...emptyRow('tools', null),
        name: fill(tr('Tools {count}'), { count: request.tools.length }),
        lead: firstLine(request.tools.map(tool => tool.name).join(' · ')),
        body: {
            kind: 'rows',
            rows: request.tools.map((tool, index) => ({
                ...emptyRow(`tools.${index}`, tool.path),
                name: tool.name,
                note: '',
                lead: firstLine(tool.description ?? ''),
                body: { kind: 'tool', description: tool.description ?? '', schema: tool.parameters },
            })),
        },
    };
}

function toolNames(view: ExchangeView): Map<string, string> {
    const names = new Map<string, string>();
    const messages = [...view.request.messages, ...(view.response?.candidates ?? [])];
    for (const part of messages.flatMap(message => message.parts)) {
        if (part.type === 'toolCall') {
            names.set(part.id, part.name);
        }
    }
    return names;
}

export function requestMessages(outline: Outline): OutlineMessage[] {
    return outline.items.flatMap(item => item.kind === 'fold' ? item.fold.messages : [item.message]);
}

function eachRow(outline: Outline, visit: (row: OutlineRow) => void): void {
    const walk = (row: OutlineRow) => {
        visit(row);
        if (row.body?.kind === 'rows') {
            row.body.rows.forEach(walk);
        }
    };
    outline.head.forEach(walk);
    for (const message of [...requestMessages(outline), ...(outline.response?.messages ?? [])]) {
        message.rows.forEach(walk);
    }
}

/** The rows open before the reader touches anything. */
export function defaultOpenRows(outline: Outline): Set<string> {
    const ids = new Set<string>();
    eachRow(outline, row => row.open && ids.add(row.id));
    return ids;
}

/** Every row and fold that can be opened. */
export function openableRows(outline: Outline): Set<string> {
    const ids = new Set(outline.items.flatMap(item => item.kind === 'fold' ? [item.fold.id] : []));
    eachRow(outline, row => row.body !== null && ids.add(row.id));
    return ids;
}

export function changedRows(outline: Outline): Set<string> {
    const ids = new Set<string>();
    eachRow(outline, row => row.change !== null && row.body !== null && ids.add(row.id));
    return ids;
}
