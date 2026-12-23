import type {
    ProvenancePiece,
    ProvenanceSegmentKind,
    ProvenanceSourceKind,
    Translate,
    WorldInfoInjectedLevel,
    WorldInfoRecallSource,
    WorldInfoRetrievalEntryTrace,
    WorldInfoRetrievalTrace,
    WorldInfoTraceScope,
    WorldInfoTraceStrategy,
} from './RequestInspectorContract';
import { fill } from './format';

const SEGMENT_LABELS: Record<ProvenanceSegmentKind, string> = {
    static_prefix: 'Static prefix',
    history: 'History',
    ephemeral_tail: 'Ephemeral tail',
};

const SOURCE_KIND_LABELS: Record<ProvenanceSourceKind, string> = {
    preset: 'Preset',
    character: 'Character',
    persona: 'Persona',
    worldinfo_l0: 'WorldInfo L0',
    worldinfo_l1: 'WorldInfo L1',
    worldinfo_l2: 'WorldInfo L2',
    template_inject: 'Template @INJECT',
    scene_state: 'Scene state',
    chat: 'Chat',
    tool_catalog: 'Tool catalog',
    skill_catalog: 'Skill catalog',
    agent_system: 'Agent system',
    agent_task: 'Agent task',
};

const WORLD_INFO_RECALL_SOURCE_LABELS: Record<WorldInfoRecallSource, string> = {
    constant: 'Constant',
    sticky: 'Sticky',
    decorator: 'Decorator',
    green_light: 'Green-light',
    fts5: 'FTS5',
    vector: 'Vector',
    graph: 'Graph',
};

const WORLD_INFO_SCOPE_LABELS: Record<WorldInfoTraceScope, string> = {
    chat: 'Chat',
    persona: 'Persona',
    character: 'Character',
    global: 'Global',
};

const WORLD_INFO_STRATEGY_LABELS: Record<WorldInfoTraceStrategy, string> = {
    evenly: 'Evenly',
    character_first: 'Character first',
    global_first: 'Global first',
};

const WORLD_INFO_TIER_LABELS: Record<string, string> = {
    tier_a_constant: 'Tier A · Constant',
    tier_a_constant_dynamic: 'Tier A · Volatile constant',
    tier_a: 'Tier A',
    tier_b: 'Tier B',
    tier_c: 'Tier C',
};

const WORLD_INFO_DROP_REASON_LABELS: Record<string, string> = {
    budget_exceeded: 'Budget exceeded',
    global_constant_pool_exceeded: 'Global constant pool cap',
    global_dynamic_pool_exceeded: 'Global dynamic pool cap',
    safety_ceiling_exceeded: 'Safety ceiling exceeded',
    empty_after_render: 'Empty after render',
};

export function segmentLabel(segment: ProvenanceSegmentKind, tr: Translate): string {
    return tr(SEGMENT_LABELS[segment] ?? segment);
}

export function sourceKindLabel(kind: ProvenanceSourceKind, tr: Translate): string {
    return tr(SOURCE_KIND_LABELS[kind] ?? kind);
}

export function worldInfoRecallSourceLabel(source: WorldInfoRecallSource, tr: Translate): string {
    return tr(WORLD_INFO_RECALL_SOURCE_LABELS[source] ?? source);
}

export function worldInfoScopeLabel(scope: WorldInfoTraceScope, tr: Translate): string {
    return tr(WORLD_INFO_SCOPE_LABELS[scope] ?? scope);
}

export function worldInfoStrategyLabel(strategy: WorldInfoTraceStrategy, tr: Translate): string {
    return tr(WORLD_INFO_STRATEGY_LABELS[strategy] ?? strategy);
}

export function worldInfoTierLabel(tier: string, tr: Translate): string {
    const label = WORLD_INFO_TIER_LABELS[tier];
    return label ? tr(label) : tier;
}

export function worldInfoDropReasonLabel(reason: string, tr: Translate): string {
    const label = WORLD_INFO_DROP_REASON_LABELS[reason];
    return label ? tr(label) : reason;
}

export function worldInfoLevelLabel(level: WorldInfoInjectedLevel, tr: Translate): string {
    return level === 'dropped' ? tr('Dropped') : level.toUpperCase();
}

export type WorldInfoTraceSummary = {
    admittedCount: number;
    droppedCount: number;
    volatileCount: number;
    ejsRollbackCount: number;
};

/** Derives admitted/dropped/isolated/rollback counts, preferring Rust pool counters when present. */
export function summarizeWorldInfoTrace(trace: WorldInfoRetrievalTrace): WorldInfoTraceSummary {
    let entryAdmitted = 0;
    let entryDropped = 0;
    let volatileCount = 0;
    let entryRollback = 0;
    for (const entry of trace.entries ?? []) {
        if (entry.injectedLevel === 'dropped') {
            entryDropped += 1;
        } else {
            entryAdmitted += 1;
        }
        if (entry.volatileIsolated) {
            volatileCount += 1;
        }
        if (entry.ejsRolledBack) {
            entryRollback += 1;
        }
    }
    return {
        admittedCount: trace.pools?.admittedCount ?? entryAdmitted,
        droppedCount: trace.pools?.droppedCount ?? entryDropped,
        volatileCount,
        ejsRollbackCount: trace.pools?.ejsRollbackCount ?? entryRollback,
    };
}

/** Shared search text for a single WorldInfo entry, used by outline search and trace filtering. */
export function worldInfoEntrySearchText(entry: WorldInfoRetrievalEntryTrace, tr: Translate): string {
    return [
        entry.comment,
        `${entry.book}#${entry.uid}`,
        entry.tier,
        worldInfoTierLabel(entry.tier, tr),
        entry.injectedLevel,
        worldInfoLevelLabel(entry.injectedLevel, tr),
        entry.scope ? `${entry.scope} ${worldInfoScopeLabel(entry.scope, tr)}` : '',
        ...(entry.sources ?? []).map(source => `${source} ${worldInfoRecallSourceLabel(source, tr)}`),
        entry.droppedReason ? `${entry.droppedReason} ${worldInfoDropReasonLabel(entry.droppedReason, tr)}` : '',
        entry.volatileIsolated ? tr('KV isolated') : '',
        entry.ejsRolledBack ? tr('EJS rolled back') : '',
    ].filter(Boolean).join(' ');
}

/** Searchable text for an entire WorldInfo retrieval trace row. */
export function worldInfoTraceSearchText(trace: WorldInfoRetrievalTrace, tr: Translate): string {
    return [
        trace.strategy ? `${trace.strategy} ${worldInfoStrategyLabel(trace.strategy, tr)}` : '',
        ...(trace.entries ?? []).map(entry => worldInfoEntrySearchText(entry, tr)),
        ...(trace.diagnostics ?? []),
    ].filter(Boolean).join('\n');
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
