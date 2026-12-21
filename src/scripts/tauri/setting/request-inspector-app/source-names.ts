import type {
    ProvenancePiece,
    ProvenanceSegmentKind,
    ProvenanceSourceKind,
    Translate,
} from './RequestInspectorContract';
import { fill } from './format';

const SEGMENT_LABELS: Record<ProvenanceSegmentKind, string> = {
    staticPrefix: 'Static prefix',
    history: 'History',
    ephemeralTail: 'Ephemeral tail',
};

const SOURCE_KIND_LABELS: Record<ProvenanceSourceKind, string> = {
    preset: 'Preset',
    character: 'Character',
    persona: 'Persona',
    worldinfoL0: 'WorldInfo L0',
    worldinfoL1: 'WorldInfo L1',
    worldinfoL2: 'WorldInfo L2',
    templateInject: 'Template @INJECT',
    sceneState: 'Scene state',
    chat: 'Chat',
    toolCatalog: 'Tool catalog',
    skillCatalog: 'Skill catalog',
    agentSystem: 'Agent system',
    agentTask: 'Agent task',
};

export function segmentLabel(segment: ProvenanceSegmentKind, tr: Translate): string {
    return tr(SEGMENT_LABELS[segment] ?? segment);
}

export function sourceKindLabel(kind: ProvenanceSourceKind, tr: Translate): string {
    return tr(SOURCE_KIND_LABELS[kind] ?? kind);
}

/** Extracts numeric chat message index from Rust provenance identifier (`chat:<N>`). */
export function parseChatMessageId(piece: ProvenancePiece): number | null {
    if (piece.sourceKind !== 'chat') {
        return null;
    }
    const match = /^chat:(\d+)$/.exec(piece.identifier);
    return match ? Number(match[1]) : null;
}

export function formatProvenancePieceName(piece: ProvenancePiece, tr: Translate): { name: string; note: string } {
    const chatId = parseChatMessageId(piece);
    const name = chatId !== null
        ? fill(tr('Chat #{id}'), { id: chatId })
        : (piece.label || piece.identifier || sourceKindLabel(piece.sourceKind, tr));
    const notes: string[] = [
        segmentLabel(piece.segment, tr),
        sourceKindLabel(piece.sourceKind, tr),
    ];
    if (piece.cachePinned) {
        notes.push(tr('Cache pinned'));
    }
    return { name, note: notes.join(' · ') };
}
