import { formatBytes } from '../format-bytes.js';
import type { MessageView, PartView, PromptProvenance, ProvenancePiece, Translate } from './RequestInspectorContract';
import { fill, firstLine, formatCount } from './format';
import type { OutlineMessage, OutlineRow, RowOrigin, TextLabel, Tone } from './outline';
import { formatProvenancePieceName, parseChatMessageId, segmentLabel } from './source-names';

export const SYSTEM_MESSAGE = -1;

const TONES: Record<string, Tone> = {
    system: 'system',
    developer: 'system',
    user: 'user',
    assistant: 'assistant',
    model: 'assistant',
    tool: 'tool',
    function: 'tool',
};

/** What building one message reads from Rust-native provenance (zero substring lookup). */
export type Context = {
    tr: Translate;
    provenance: PromptProvenance | null;
    /** Maps request message index (`SYSTEM_MESSAGE` = -1, else 0..N) to Rust provenance pieces. */
    piecesByMessage: Map<number, ProvenancePiece[]>;
    toolNames: Map<string, string>;
};

/**
 * Indexes Rust-native `PromptProvenance.pieces` directly by compiled `messageIndex`.
 * When a provider lifts leading system messages into `request.system`, compiled indices
 * `0..staticPrefixEndIndex` map to `SYSTEM_MESSAGE` (`-1`) and remaining messages shift cleanly.
 */
export function indexProvenancePieces(
    hasSeparateSystem: boolean,
    provenance: PromptProvenance | null,
): Map<number, ProvenancePiece[]> {
    const map = new Map<number, ProvenancePiece[]>();
    if (!provenance) {
        return map;
    }
    const systemOffset = hasSeparateSystem ? provenance.staticPrefixEndIndex : 0;
    for (const piece of provenance.pieces) {
        const rawIndex = piece.messageIndex;
        if (rawIndex === undefined || rawIndex === null) {
            continue;
        }
        const targetIndex = hasSeparateSystem && rawIndex < provenance.staticPrefixEndIndex
            ? SYSTEM_MESSAGE
            : rawIndex - systemOffset;
        const list = map.get(targetIndex) ?? [];
        list.push(piece);
        map.set(targetIndex, list);
    }
    return map;
}

/**
 * The rows of one message. Both preview and historical logged exchanges share the exact
 * same Rust-native provenance mapping.
 */
export function buildMessage(
    context: Context,
    side: 'request' | 'response',
    index: number,
    message: Pick<MessageView, 'role' | 'parts'> & { name?: string; path?: string },
    note: string,
): OutlineMessage {
    const { tr } = context;
    const id = `${side}.${index}`;
    const open = side === 'response';
    const pieces = side === 'request' ? (context.piecesByMessage.get(index) ?? []) : [];
    const rows: OutlineRow[] = [];
    const chatIds: number[] = [];
    let hasNonChatPiece = false;

    for (const piece of pieces) {
        const chatId = parseChatMessageId(piece);
        if (chatId !== null) {
            chatIds.push(chatId);
        } else {
            hasNonChatPiece = true;
        }
    }

    const totalPieceTokens = pieces.length > 0
        ? pieces.reduce((sum, piece) => sum + piece.tokens, 0)
        : null;
    const singlePiece = pieces.length === 1 ? pieces[0] ?? null : null;
    const primarySegment = pieces[0]?.segment ?? null;
    const allPinned = pieces.length > 0 && pieces.every(piece => piece.cachePinned);
    const pieceOrigin: RowOrigin | null = singlePiece
        ? { chat: singlePiece.sourceKind === 'chat', key: `${singlePiece.sourceKind}:${singlePiece.identifier}` }
        : (pieces.length > 1
            ? { chat: false, key: pieces.map(p => `${p.sourceKind}:${p.identifier}`).join('|') }
            : null);

    message.parts.forEach((part, partIndex) => {
        const rowId = `${id}.${partIndex}`;
        const path = part.path ?? null;
        switch (part.type) {
            case 'text': {
                const row = textRow(rowId, part.text, path, open);
                if (singlePiece) {
                    const info = formatProvenancePieceName(singlePiece, tr);
                    row.name = info.name;
                    row.note = info.note;
                } else if (pieces.length > 1 && primarySegment) {
                    row.name = segmentLabel(primarySegment, tr);
                    row.note = fill(tr('{count} sources'), { count: pieces.length });
                }
                row.origin = pieceOrigin;
                if (partIndex === 0 && totalPieceTokens !== null) {
                    row.tokens = totalPieceTokens;
                }
                if (allPinned) {
                    row.tags.push(tr('Cache pinned'));
                }
                if (part.cacheBreakpoint) {
                    row.tags.push(tr('Cache breakpoint'));
                }
                rows.push(row);
                break;
            }
            case 'reasoning':
                rows.push({
                    ...textRow(rowId, part.text, path, false),
                    name: tr('Reasoning'),
                    lead: fill(tr('{count} chars'), { count: formatCount(part.text.length) }),
                });
                break;
            case 'nativeState':
                break;
            case 'media':
                rows.push({
                    ...emptyRow(rowId, path),
                    name: tr('Media'),
                    lead: [part.mime, part.encodedLength === undefined ? '' : formatBytes(Math.floor(part.encodedLength * 3 / 4))]
                        .filter(Boolean).join(' · '),
                    body: part.url === undefined ? null : { kind: 'text', text: part.url, labels: [] },
                });
                break;
            case 'toolCall': {
                const singleInfo = singlePiece ? formatProvenancePieceName(singlePiece, tr) : null;
                rows.push({
                    ...emptyRow(rowId, path),
                    name: singleInfo?.name ?? '',
                    lead: firstLine(callLead(part.name, part.arguments, part.argumentsText)),
                    code: true,
                    origin: pieceOrigin,
                    tokens: partIndex === 0 ? totalPieceTokens : null,
                    body: part.argumentsText === undefined
                        ? { kind: 'json', value: part.arguments }
                        : { kind: 'text', text: part.argumentsText, labels: [] },
                    tags: part.argumentsText === undefined ? [] : [tr('Not valid JSON')],
                });
                break;
            }
            case 'toolResult': {
                const text = resultText(part.parts);
                rows.push({
                    ...textRow(rowId, text, path, false),
                    name: fill(tr('{name} result'), {
                        name: part.name ?? context.toolNames.get(part.callId) ?? part.callId,
                    }),
                    origin: pieceOrigin,
                    tokens: partIndex === 0 ? totalPieceTokens : null,
                    tags: part.isError ? [tr('Error')] : [],
                });
                break;
            }
            case 'other':
                rows.push({
                    ...emptyRow(rowId, path),
                    name: part.label,
                    lead: firstLine(compact(part.value)),
                    code: true,
                    body: { kind: 'json', value: part.value },
                });
                break;
        }
    });

    const tone = TONES[message.role] ?? 'system';
    const first = rows[0];
    if (first && message.name) {
        first.note = [message.name, first.note].filter(Boolean).join(' · ');
    }
    const defaultNote = pieces.length > 1 && primarySegment
        ? `${segmentLabel(primarySegment, tr)} · ${fill(tr('{count} sources'), { count: pieces.length })}`
        : '';

    return {
        id,
        role: message.role,
        tone,
        note: note || defaultNote,
        tokens: totalPieceTokens,
        path: message.path ?? null,
        rows,
        dialogue: tone !== 'system' && !hasNonChatPiece,
        chatIds,
    };
}

export function emptyRow(id: string, path: string | null): OutlineRow {
    return {
        id, name: '', note: '', lead: '', code: false, body: null, tokens: null, path, tags: [], open: false,
        origin: null, change: null,
    };
}

function textRow(id: string, text: string, path: string | null, open: boolean, labels: TextLabel[] = []): OutlineRow {
    return { ...emptyRow(id, path), lead: firstLine(text), body: { kind: 'text', text, labels }, open };
}

export function promptMessage(prompt: string): OutlineMessage {
    return {
        id: 'prompt',
        role: 'prompt',
        tone: 'system',
        note: '',
        tokens: null,
        path: '/prompt',
        rows: [textRow('prompt.0', prompt, '/prompt', true)],
        dialogue: false,
        chatIds: [],
    };
}

function callLead(name: string, args: unknown, argumentsText: string | undefined): string {
    if (argumentsText !== undefined) {
        return `${name}(${firstLine(argumentsText)})`;
    }
    if (args === null || typeof args !== 'object' || Array.isArray(args)) {
        return `${name}(${args === undefined ? '' : compact(args)})`;
    }
    return `${name}(${Object.entries(args).map(([key, value]) => `${key}: ${compact(value)}`).join(', ')})`;
}

function resultText(parts: PartView[]): string {
    return parts.map(part => {
        switch (part.type) {
            case 'text':
            case 'reasoning': return part.text;
            case 'media': return `[${part.mime}]`;
            case 'other': return compact(part.value);
            default: return '';
        }
    }).filter(Boolean).join('\n');
}

export function compact(value: unknown): string {
    return JSON.stringify(value) ?? '';
}
