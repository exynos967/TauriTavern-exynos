import type { PreviewChatBucket, PreviewFixtureState } from '../clientTypes.ts';
import type {
    LanSyncDeviceSummary, LlmConnectionConfig, NativeAgentProfileSummary, NativeAgentRunSummary,
    NativeAgentSessionSummary, NativeBranchStateNode, NativeCharacterSummary, NativeChatMessage,
    NativeCommitGenerationMessageInput, NativeCompiledPiece, NativeEjsPreviewResult,
    NativeLlmConnectionSummary, NativeMcpServerSummary, NativePresetSummary, NativeScriptItem,
    NativeSettingsSnapshot, NativeSyncStatus, NativeWorldBookSummary, NativeWorldEntry,
    NativeWorldSearchHit, NativeWorldSearchMode, QuickReplySetItem, TtSyncServerSummary,
} from '../types.ts';
import { asStr, asStrArr, decodeJsonPayload, extractPresetNumbers, HTML_SANDBOX_RE, isRecord, stripPng } from './mappers.ts';
import { buildV2CharacterCardJson, mapQuickReplySet, mapRegexScriptItem } from './managementClient.ts';

export type { PreviewChatBucket, PreviewFixtureState };

export const PREVIEW_NOW_MS = Date.UTC(2026, 11, 20, 14, 30, 0);
export const PREVIEW_STATUS_HUD_HTML = '<div class="tt-mvu-card" style="font-family:system-ui,sans-serif;background:linear-gradient(135deg,#131926,#1d2638);color:#e8edf7;border:1px solid #32415f;border-radius:12px;padding:12px 14px;"><div style="display:flex;justify-content:space-between;align-items:center;margin-bottom:8px;"><strong style="font-size:13px;">钟楼档案 · MVU 状态栏</strong><span style="font-size:11px;color:#8ab4ff;">黄昏 · 初雪</span></div><div style="display:grid;grid-template-columns:repeat(3,1fr);gap:8px;font-size:12px;"><div style="background:rgba(255,255,255,.04);padding:6px 8px;border-radius:8px;">好感度 <b>74</b></div><div style="background:rgba(255,255,255,.04);padding:6px 8px;border-radius:8px;">信赖度 <b>68</b></div><div style="background:rgba(255,255,255,.04);padding:6px 8px;border-radius:8px;">同步率 <b>92%</b></div></div><div style="margin-top:8px;font-size:11px;color:#9fb0cc;">持有线索：怀表钥匙 · 泛黄手记 · 钟楼密室图纸</div><script>document.currentScript?.parentElement?.setAttribute("data-mvu-ready","1");</script></div>';

const OPEN_PRESET_JSON = JSON.stringify({ temperature: 0.85, top_p: 0.92, openai_max_context: 32768, openai_max_tokens: 2048, prompts: [{ identifier: 'main', name: 'Narrative Director (EJS)', role: 'system', content: '当前场景：<%= getvar("location") || "星渊钟楼" %>｜阶段：<%= getvar("phase") || "黄昏" %>｜好感：<%= getvar("affection") || 74 %>。' }, { identifier: 'world_anchor', name: 'Lore Continuity', role: 'system', content: '严格遵守已激活世界书条目与分支状态树。' }] }, null, 2);
const STUDIO_PRESET_JSON = JSON.stringify({ temperature: 0.25, top_p: 0.9, openai_max_context: 65536, openai_max_tokens: 4096, prompts: [{ identifier: 'agent_core', name: 'Deterministic Studio', role: 'system', content: 'Structured reasoning, tool grounding, and exact provenance tracking.' }] }, null, 2);
const INSTRUCT_PRESET_JSON = JSON.stringify({ temperature: 0.78, top_p: 0.95, max_context: 16384, max_tokens: 1024, system_sequence: '<|im_start|>system\n', input_sequence: '<|im_start|>user\n', output_sequence: '<|im_start|>assistant\n' }, null, 2);

export const cloneValue = <T,>(value: T): T => JSON.parse(JSON.stringify(value)) as T;
export const estimateTokens = (text: string): number => Math.max(1, Math.ceil(text.trim().length / 3.2));

export function resolveActiveStateId(messages: NativeChatMessage[], upTo?: number, targetSwipe?: number): string | null {
    if (messages.length === 0) return null;
    const end = upTo !== undefined ? Math.min(Math.max(0, upTo), messages.length - 1) : messages.length - 1;
    const endMsg = messages[end];
    if (endMsg) {
        const sw = targetSwipe ?? endMsg.swipeId;
        const hit = endMsg.swipeStateIds?.[sw] ?? (sw === endMsg.swipeId ? endMsg.stateId : null);
        if (hit) return hit;
    }
    for (let i = end - 1; i >= 0; i -= 1) {
        const m = messages[i];
        const sid = m ? (m.swipeStateIds?.[m.swipeId] ?? m.stateId ?? null) : null;
        if (sid) return sid;
    }
    return null;
}

export function deleteNestedPath(obj: Record<string, unknown>, path: string): void {
    if (Object.prototype.hasOwnProperty.call(obj, path)) { delete obj[path]; return; }
    const parts = path.split('.').filter(Boolean);
    let cur: Record<string, unknown> = obj;
    for (let i = 0; i < parts.length - 1; i += 1) {
        const key = parts[i];
        if (!key || !isRecord(cur[key])) return;
        cur = cur[key];
    }
    const leaf = parts[parts.length - 1];
    if (leaf) delete cur[leaf];
}

export function parseRangeIndices(range: string, total: number): number[] {
    if (total === 0) return [];
    const norm = (n: number): number => Math.min(total - 1, Math.max(0, n < 0 ? total + n : n));
    const trimmed = range.trim() || '0--1';
    const match = /^(-?\d+)-(-?\d+)$/u.exec(trimmed);
    if (match?.[1] && match[2]) {
        const start = norm(Number(match[1])); const end = norm(Number(match[2]));
        const out: number[] = [];
        for (let i = start; i <= end; i += 1) out.push(i);
        return out;
    }
    const single = Number(trimmed);
    if (Number.isInteger(single)) { const idx = single < 0 ? total + single : single; return idx >= 0 && idx < total ? [idx] : []; }
    return Array.from({ length: total }, (_, i) => i);
}

export function validatePreviewGenerationCommit(bucket: PreviewChatBucket, input: NativeCommitGenerationMessageInput): void {
    if (!input.characterAvatar.trim() || !input.fileName.trim()) throw new Error('characterAvatar and fileName are required');
    if (!input.content.trim()) throw new Error('Generated content cannot be empty');
    if (input.mode === 'chat') return;
    if (input.mode !== 'continue' && input.mode !== 'regenerate') throw new Error(`Unsupported generation commit mode: '${String(input.mode)}'`);
    if (input.targetMessageId === undefined || !Number.isInteger(input.targetMessageId)) throw new Error(`mode '${input.mode}' requires targetMessageId`);
    const target = bucket.messages[input.targetMessageId];
    if (!target) throw new Error(`Target message ${input.targetMessageId} out of bounds (len=${bucket.messages.length})`);
    if (target.role !== 'assistant' || target.isSystem) throw new Error(`Cannot ${input.mode} non-assistant floor #${input.targetMessageId}`);
}

export function applyPreviewGenerationCommit(
    bucket: PreviewChatBucket, input: NativeCommitGenerationMessageInput, effectiveStateId: string | null, nextId: string,
): { messageId: number; swipeId: number } {
    validatePreviewGenerationCommit(bucket, input);
    const trimmedReasoning = input.reasoning?.trim() || undefined;
    if (input.mode === 'chat') {
        const messageId = bucket.messages.length;
        bucket.messages.push({
            id: nextId, messageId, role: 'assistant', name: input.name, content: input.content,
            ...(trimmedReasoning ? { reasoning: trimmedReasoning } : {}), swipes: [input.content], swipeId: 0,
            swipeStateIds: [effectiveStateId], swipeReasonings: [trimmedReasoning ?? null],
            sendDate: input.sendDate, stateId: effectiveStateId, hasSandboxHtml: HTML_SANDBOX_RE.test(input.content),
        });
        bucket.summary.messageCount = bucket.messages.length; bucket.summary.lastMessage = input.content.slice(0, 80); bucket.summary.updatedAtMs = Date.now();
        return { messageId, swipeId: 0 };
    }
    const idx = input.targetMessageId;
    if (idx === undefined) throw new Error(`mode '${input.mode}' requires targetMessageId`);
    const msg = bucket.messages[idx];
    if (!msg) throw new Error(`Target message ${idx} out of bounds`);
    const swipes = msg.swipes.length > 0 ? msg.swipes.slice() : [msg.content];
    const curSwipe = Math.min(Math.max(0, msg.swipeId), swipes.length - 1);
    const swipeStateIds: Array<string | null> = Array.from({ length: swipes.length }, (_, i) => msg.swipeStateIds?.[i] ?? null);
    const swipeReasonings: Array<string | null> = Array.from({ length: swipes.length }, (_, i) => msg.swipeReasonings?.[i] ?? null);
    if (swipeStateIds[curSwipe] === null && msg.stateId) swipeStateIds[curSwipe] = msg.stateId;
    if (swipeReasonings[curSwipe] === null && msg.reasoning) swipeReasonings[curSwipe] = msg.reasoning;
    let nextSwipeId: number; let finalContent: string;
    if (input.mode === 'continue') {
        finalContent = `${msg.content}${input.content}`; swipes[curSwipe] = finalContent; nextSwipeId = curSwipe;
        if (effectiveStateId) swipeStateIds[nextSwipeId] = effectiveStateId;
        if (trimmedReasoning) swipeReasonings[nextSwipeId] = trimmedReasoning;
    } else {
        finalContent = input.content; swipes.push(finalContent); nextSwipeId = swipes.length - 1;
        swipeStateIds.push(effectiveStateId); swipeReasonings.push(trimmedReasoning ?? null);
    }
    msg.content = finalContent; msg.swipes = swipes; msg.swipeId = nextSwipeId; msg.swipeStateIds = swipeStateIds; msg.swipeReasonings = swipeReasonings;
    msg.sendDate = input.sendDate; msg.hasSandboxHtml = HTML_SANDBOX_RE.test(finalContent);
    if (effectiveStateId) msg.stateId = effectiveStateId; else if (input.mode === 'regenerate') msg.stateId = null;
    if (trimmedReasoning) msg.reasoning = trimmedReasoning; else if (input.mode === 'regenerate') delete msg.reasoning;
    if (idx === bucket.messages.length - 1) bucket.summary.lastMessage = finalContent.slice(0, 80);
    bucket.summary.updatedAtMs = Date.now();
    return { messageId: idx, swipeId: nextSwipeId };
}

export function buildPreviewStreamChunks(mode: string | undefined, charName: string, snippet: string): string[] {
    if (mode === 'impersonate') {
        return [`我凝视着${charName}手中的怀表，低声试探：`, '“如果十三年前的停摆并非意外，那三页遗失的日志里一定写着见证者的名字。”'];
    }
    if (mode === 'continue') {
        return ['话音未落，钟楼顶层突然传来一阵沉闷的发条松动声。', '她顺势合上档案夹，目光越过你的肩头望向漆黑的楼梯口。'];
    }
    if (charName === 'Lyra Vance') {
        return ['Lyra checks the telemetry checksum against Dock Seven\'s mirror. ', `"${snippet}" — matches the four-second phase drop. `, 'She seals the neural spool.'];
    }
    return [`${charName}轻轻合上卷宗，在昏黄台灯下听完你的判断。`, `“关于‘${snippet}’，我刚才核对过钟摆室的刻痕记录——`, '只要顺着螺旋暗梯下行，就能在午夜敲钟前拿到遗失的三页日志。”\n\n', PREVIEW_STATUS_HUD_HTML];
}

export function searchPreviewWorldBooks(
    worldBooks: Map<string, { meta: NativeWorldBookSummary; entries: NativeWorldEntry[] }>,
    query: string,
    opts?: { books?: string[]; modes?: NativeWorldSearchMode[]; topK?: number },
): NativeWorldSearchHit[] {
    const needle = query.trim().toLowerCase();
    const targetBooks = opts?.books && opts.books.length > 0 ? new Set(opts.books) : null;
    const modes = opts?.modes && opts.modes.length > 0 ? opts.modes : ['keyword', 'fts', 'graph'];
    const hits: NativeWorldSearchHit[] = [];
    for (const [bookName, bucket] of worldBooks.entries()) {
        if (targetBooks && !targetBooks.has(bookName)) continue;
        for (const entry of bucket.entries) {
            const hay = `${entry.comment} ${entry.keys.join(' ')} ${entry.content}`.toLowerCase();
            if (needle && !hay.includes(needle) && !entry.keys.some((k) => needle.includes(k.toLowerCase()))) continue;
            const keyMatch = entry.keys.some((k) => needle && k.toLowerCase().includes(needle));
            hits.push({ entryRef: `worldinfo:${bookName}#${entry.uid}`, book: bookName, uid: entry.uid, comment: entry.comment, keys: entry.keys.slice(), score: keyMatch ? 0.96 : 0.78, sources: keyMatch ? modes : ['fts'], l1Card: entry.l1Card, tokenCount: entry.tokenCount });
        }
    }
    hits.sort((a, b) => b.score - a.score);
    return hits.slice(0, opts?.topK ?? 12);
}

export function buildPreviewContextResult(
    bucket: PreviewChatBucket,
    input: { characterName: string; presetName?: string; activeWorldBooks?: string[] },
): NativeEjsPreviewResult {
    const pieces: NativeCompiledPiece[] = [
        { label: `Preset · ${input.presetName || 'TauriTavern RP Narrative v2'}`, segment: 'static_prefix', sourceKind: 'preset', tokens: 340, preview: 'Narrative Director system prefix (KV-cache pinned).' },
        { label: `Character · ${input.characterName}`, segment: 'static_prefix', sourceKind: 'character', tokens: 260, preview: 'Character card definition & scenario.' },
        { label: 'WorldInfo · L0/L1/L2', segment: 'ephemeral_tail', sourceKind: 'worldinfo_l1', tokens: 255, preview: (input.activeWorldBooks ?? ['星渊钟楼设定集']).join(', ') },
        { label: `Chat History (${bucket.messages.length} msgs)`, segment: 'history', sourceKind: 'chat', tokens: bucket.messages.reduce((sum, m) => sum + estimateTokens(m.content), 0), preview: bucket.summary.lastMessage },
    ];
    const totalTokens = pieces.reduce((sum, p) => sum + p.tokens, 0);
    return { renderedText: pieces.map((p) => `[${p.segment}] ${p.label} (${p.tokens} tok)`).join('\n'), diagnostics: ['Static prefix cache boundary locked at piece #2.'], mutations: [], compiledPieces: pieces, totalTokens };
}

export function renderSafeEjsPreview(source: string, variables: Record<string, unknown>, characterName: string) {
    const diagnostics: string[] = [];
    const mutations: Array<{ scope: string; key: string; value: unknown }> = [];
    let rendered = source.replaceAll('{{char}}', characterName || '林清禾').replaceAll('{{user}}', '调查员');
    rendered = rendered.replace(/<%=\s*getvar\(\s*['"]([^'"]+)['"]\s*\)(?:\s*\|\|\s*['"]([^'"]*)['"])?\s*%>/gu, (_m, key: string, fb?: string) => {
        const cur = variables[key];
        if (cur === undefined || cur === null) return fb ?? '';
        return typeof cur === 'string' || typeof cur === 'number' || typeof cur === 'boolean' ? String(cur) : JSON.stringify(cur);
    });
    rendered = rendered.replace(/<%\s*setvar\(\s*['"]([^'"]+)['"]\s*,\s*(['"]?[^)'"]+['"]?)\s*\);?\s*%>/gu, (_m, key: string, rawVal: string) => {
        const cleaned = rawVal.trim().replace(/^['"]|['"]$/gu, '');
        const numeric = Number(cleaned);
        mutations.push({ scope: 'chat', key, value: cleaned !== '' && Number.isFinite(numeric) ? numeric : cleaned });
        return '';
    });
    if (rendered.includes('<%') || rendered.includes('%>')) diagnostics.push('Preview dry-run evaluated safe getvar/setvar tags; complex blocks run in Rust QuickJS.');
    return { rendered, diagnostics, mutations };
}

export function createInitialCharacters(): NativeCharacterSummary[] {
    return [
        { avatar: 'lin-qinghe.png', name: '林清禾', worldBook: '星渊钟楼设定集', chatCount: 2, dateAdded: PREVIEW_NOW_MS - 86_400_000 * 5, description: '星渊学院钟楼档案室的守秘研究员，掌管失落的发条怀表与逆时文献。', firstMes: '雪落到钟楼高窗上时，林清禾合上手中的黄铜怀表，抬眼望向推门而入的你。', tags: ['中文RP', '奇幻悬疑', 'MVU状态栏', 'TavernHelper'] },
        { avatar: 'lyra-vance.png', name: 'Lyra Vance', worldBook: 'Orbital Station Veridian', chatCount: 1, dateAdded: PREVIEW_NOW_MS - 86_400_000 * 3, description: 'Independent archival investigator on Orbital Ring Veridian, specializing in memory-tape forensics.', firstMes: 'Rain never reaches Dock Seven, only condensation dripping off pressurized bulkheads.', tags: ['Sci-Fi Noir', 'Investigation', 'English RP'] },
        { avatar: 'haruka-studio.png', name: 'Haruka · 剧本架构师', worldBook: '星渊钟楼设定集', chatCount: 1, dateAdded: PREVIEW_NOW_MS - 86_400_000, description: '双语世界观与 EJS 提示词工程协作者，擅长 WorldInfo 分层检索与分支状态树设计。', firstMes: '工作台已就绪。告诉我你想校验哪段 EJS 模板，或者哪本 WorldInfo 需要补充图谱边。', tags: ['Prompt Studio', 'Bilingual', 'EJS'] },
    ];
}

function buildLongChatBucket(count: number): PreviewChatBucket {
    const stableChatId = 'chat_lin_clocktower_20261220';
    const messages: NativeChatMessage[] = [];
    const states: NativeBranchStateNode[] = [];
    for (let i = 0; i < count; i += 1) {
        const isUser = i % 2 === 1;
        const primary = `Floor #${i} · ${isUser ? '调查员记录线索' : '林清禾校对钟楼档案'}`;
        const alt = `Floor #${i} · 备选分支叙事`;
        const st0 = `st_long_${i}_0`; const st1 = `st_long_${i}_1`;
        messages.push({ id: `long-msg-${i}`, messageId: i, role: isUser ? 'user' : 'assistant', name: isUser ? '调查员' : '林清禾', content: primary, reasoning: `Reason #${i}A`, swipes: [primary, alt], swipeId: 0, swipeStateIds: [st0, st1], swipeReasonings: [`Reason #${i}A`, `Reason #${i}B`], sendDate: '2026-12-20 22:00', stateId: st0, hasSandboxHtml: false });
        states.push({ stateId: st0, parentStateId: i > 0 ? `st_long_${i - 1}_0` : null, runId: null, createdAtMs: PREVIEW_NOW_MS - (count - i) * 1000, variables: { floor: i, affection: 70 + (i % 25), swipeSlot: 0 }, sceneWorkingSet: {} });
        states.push({ stateId: st1, parentStateId: i > 0 ? `st_long_${i - 1}_0` : null, runId: null, createdAtMs: PREVIEW_NOW_MS - (count - i) * 1000 + 500, variables: { floor: i, affection: 75 + (i % 20), swipeSlot: 1 }, sceneWorkingSet: {} });
    }
    return { stableChatId, workspaceKey: `chat_preview_${stableChatId}`, messages, states, summary: { fileName: '2026-12-20@clocktower-snow.jsonl', characterAvatar: 'lin-qinghe.png', lastMessage: messages[messages.length - 1]?.content ?? '', messageCount: count, updatedAtMs: PREVIEW_NOW_MS - 120_000, stableChatId } };
}

export function createInitialChats(longChatMessages?: number): Map<string, PreviewChatBucket> {
    const t2s0 = `她将泛黄手记推过橡木桌，指尖在银色刻度上轻点两下：“十三年前的停摆记录被人为撕掉了三页。不过，你带来的这枚怀表钥匙，正好能打开地下钟摆室的暗格。”\n\n${PREVIEW_STATUS_HUD_HTML}`;
    const t2s1 = `林清禾把台灯拧亮半格，让暖光照在图纸边缘的细小刻痕上：“你确认要现在下去吗？午夜敲钟前，齿轮室的锁只会开一次。”\n\n${PREVIEW_STATUS_HUD_HTML}`;
    const t2s2 = `“别急着翻页。”她轻轻按住你的手腕，眉峰微蹙，“走廊尽头有人在听。先把这本手记放进外套内袋，我们从螺旋暗梯走。”\n\n${PREVIEW_STATUS_HUD_HTML}`;
    const open0 = `雪落到钟楼高窗上时，林清禾合上手中的黄铜怀表，抬眼望向推门而入的你。“比约定时间早了七分钟——看来你也发现了档案室里的异样。”\n\n${PREVIEW_STATUS_HUD_HTML}`;
    const open1 = `窗外初雪映亮整排旧书脊，林清禾靠在长梯边，指尖夹着一枚编号磨平的银匙。“你来得正好，钟楼底层刚传来一阵不属于报时的齿轮声。”\n\n${PREVIEW_STATUS_HUD_HTML}`;
    const r0 = '检索到世界书《银匙协议》与《星渊钟楼》；当前好感度 74，触发合作支线并推进 MVU 线索清单。';
    const r1 = '切换至齿轮室支线；好感度 78，林清禾提醒午夜敲钟前的单次开锁窗口。';
    const r2 = '切换至螺旋暗梯支线；好感度 82，触发警觉事件并转入隐秘通道。';
    const primaryBucket: PreviewChatBucket = longChatMessages && longChatMessages > 0 ? buildLongChatBucket(longChatMessages) : {
        stableChatId: 'chat_lin_clocktower_20261220', workspaceKey: 'chat_preview_chat_lin_clocktower_20261220',
        summary: { fileName: '2026-12-20@clocktower-snow.jsonl', characterAvatar: 'lin-qinghe.png', lastMessage: '她将泛黄手记推过橡木桌，指尖在银色刻度上轻点两下……', messageCount: 3, updatedAtMs: PREVIEW_NOW_MS - 120_000, stableChatId: 'chat_lin_clocktower_20261220' },
        messages: [
            { id: 'msg-0', messageId: 0, role: 'assistant', name: '林清禾', content: open0, swipes: [open0, open1], swipeId: 0, swipeStateIds: ['st_clocktower_01', 'st_clocktower_01'], swipeReasonings: [null, null], sendDate: '2026-12-20 22:10', stateId: 'st_clocktower_01', hasSandboxHtml: true },
            { id: 'msg-1', messageId: 1, role: 'user', name: '调查员', content: '我把在旧图书馆找到的怀表钥匙放在桌上：“这枚钥匙上的纹路，和你手记里画的钟摆锁芯完全一致。”', swipes: ['我把在旧图书馆找到的怀表钥匙放在桌上：“这枚钥匙上的纹路，和你手记里画的钟摆锁芯完全一致。”'], swipeId: 0, swipeStateIds: ['st_clocktower_02'], swipeReasonings: [null], sendDate: '2026-12-20 22:14', stateId: 'st_clocktower_02', hasSandboxHtml: false },
            { id: 'msg-2', messageId: 2, role: 'assistant', name: '林清禾', content: t2s0, reasoning: r0, swipes: [t2s0, t2s1, t2s2], swipeId: 0, swipeStateIds: ['st_clocktower_03', 'st_clocktower_03_b', 'st_clocktower_03_c'], swipeReasonings: [r0, r1, r2], sendDate: '2026-12-20 22:16', stateId: 'st_clocktower_03', hasSandboxHtml: true },
        ],
        states: [
            { stateId: 'st_clocktower_01', parentStateId: null, runId: null, createdAtMs: PREVIEW_NOW_MS - 600_000, variables: { affection: 70, trust: 62, location: '钟楼资料室', phase: '黄昏·初雪', inventory: ['泛黄手记'] }, sceneWorkingSet: { activeEntities: ['林清禾', '星渊钟楼'] } },
            { stateId: 'st_clocktower_02', parentStateId: 'st_clocktower_01', runId: null, createdAtMs: PREVIEW_NOW_MS - 360_000, variables: { affection: 72, trust: 65, location: '钟楼资料室', phase: '黄昏·初雪', inventory: ['怀表钥匙', '泛黄手记'] }, sceneWorkingSet: { activeEntities: ['林清禾', '怀表钥匙'] } },
            { stateId: 'st_clocktower_03', parentStateId: 'st_clocktower_02', runId: 'run_20261220_01', createdAtMs: PREVIEW_NOW_MS - 120_000, variables: { affection: 74, trust: 68, location: '钟楼资料室', phase: '黄昏·初雪', route: '暗格线', inventory: ['怀表钥匙', '泛黄手记', '钟楼密室图纸'] }, sceneWorkingSet: { activeEntities: ['林清禾', '地下钟摆室'] } },
            { stateId: 'st_clocktower_03_b', parentStateId: 'st_clocktower_02', runId: 'run_20261220_01b', createdAtMs: PREVIEW_NOW_MS - 110_000, variables: { affection: 78, trust: 72, location: '地下齿轮室入口', phase: '子夜前夕', route: '齿轮室线', inventory: ['怀表钥匙', '泛黄手记', '齿轮校准图'] }, sceneWorkingSet: { activeEntities: ['林清禾', '齿轮室'] } },
            { stateId: 'st_clocktower_03_c', parentStateId: 'st_clocktower_02', runId: 'run_20261220_01c', createdAtMs: PREVIEW_NOW_MS - 100_000, variables: { affection: 82, trust: 75, location: '螺旋暗梯', phase: '初雪·潜行', route: '暗梯线', inventory: ['怀表钥匙', '泛黄手记'] }, sceneWorkingSet: { activeEntities: ['林清禾', '螺旋暗梯'] } },
        ],
    };
    return new Map<string, PreviewChatBucket>([
        ['lin-qinghe.png::2026-12-20@clocktower-snow.jsonl', primaryBucket],
        ['lin-qinghe.png::2026-12-18@library-prolog.jsonl', {
            stableChatId: 'chat_lin_library_20261218', workspaceKey: 'chat_preview_chat_lin_library_20261218',
            summary: { fileName: '2026-12-18@library-prolog.jsonl', characterAvatar: 'lin-qinghe.png', lastMessage: '旧阅览室的玻璃穹顶下，你们第一次交换了档案编号。', messageCount: 2, updatedAtMs: PREVIEW_NOW_MS - 86_400_000 * 2, stableChatId: 'chat_lin_library_20261218' },
            messages: [
                { id: 'lib-0', messageId: 0, role: 'assistant', name: '林清禾', content: '旧阅览室的玻璃穹顶映着冬日灰云，林清禾把一份编号为 07-B 的卷宗放回书车。', swipes: ['旧阅览室的玻璃穹顶映着冬日灰云，林清禾把一份编号为 07-B 的卷宗放回书车。'], swipeId: 0, swipeStateIds: ['st_lib_01'], swipeReasonings: [null], sendDate: '2026-12-18 19:05', stateId: 'st_lib_01', hasSandboxHtml: false },
                { id: 'lib-1', messageId: 1, role: 'user', name: '调查员', content: '请问这批钟楼维修记录的借阅权限该如何申请？', swipes: ['请问这批钟楼维修记录的借阅权限该如何申请？'], swipeId: 0, swipeStateIds: ['st_lib_01'], swipeReasonings: [null], sendDate: '2026-12-18 19:08', stateId: 'st_lib_01', hasSandboxHtml: false },
            ],
            states: [{ stateId: 'st_lib_01', parentStateId: null, runId: null, createdAtMs: PREVIEW_NOW_MS - 86_400_000 * 2, variables: { affection: 52, trust: 48, location: '旧阅览室', phase: '阴天·午后' }, sceneWorkingSet: { activeEntities: ['林清禾', '旧阅览室'] } }],
        }],
        ['lyra-vance.png::2026-12-19@dock-seven-case.jsonl', {
            stableChatId: 'chat_lyra_dock7_20261219', workspaceKey: 'chat_preview_chat_lyra_dock7_20261219',
            summary: { fileName: '2026-12-19@dock-seven-case.jsonl', characterAvatar: 'lyra-vance.png', lastMessage: 'Lyra slides the encrypted neural tape across the steel counter.', messageCount: 2, updatedAtMs: PREVIEW_NOW_MS - 86_400_000, stableChatId: 'chat_lyra_dock7_20261219' },
            messages: [
                { id: 'lyra-0', messageId: 0, role: 'assistant', name: 'Lyra Vance', content: 'Rain never reaches Dock Seven, only condensation dripping off pressurized bulkheads.', swipes: ['Rain never reaches Dock Seven, only condensation dripping off pressurized bulkheads.', 'Dock Seven hums with low-frequency thruster drift.'], swipeId: 0, swipeStateIds: ['st_lyra_01', 'st_lyra_01'], swipeReasonings: [null, null], sendDate: '2026-12-19 21:40', stateId: 'st_lyra_01', hasSandboxHtml: false },
                { id: 'lyra-1', messageId: 1, role: 'user', name: 'Investigator', content: 'Run a hash comparison against the Veridian Concord telemetry mirror.', swipes: ['Run a hash comparison against the Veridian Concord telemetry mirror.'], swipeId: 0, swipeStateIds: ['st_lyra_01'], swipeReasonings: [null], sendDate: '2026-12-19 21:42', stateId: 'st_lyra_01', hasSandboxHtml: false },
            ],
            states: [{ stateId: 'st_lyra_01', parentStateId: null, runId: 'run_20261220_02', createdAtMs: PREVIEW_NOW_MS - 86_400_000, variables: { leadScore: 81, sector: 'Dock Seven', alertLevel: 'amber' }, sceneWorkingSet: { activeEntities: ['Lyra Vance', 'Dock Seven'] } }],
        }],
        ['haruka-studio.png::2026-12-20@ejs-workshop.jsonl', {
            stableChatId: 'chat_haruka_workshop_20261220', workspaceKey: 'chat_preview_chat_haruka_workshop_20261220',
            summary: { fileName: '2026-12-20@ejs-workshop.jsonl', characterAvatar: 'haruka-studio.png', lastMessage: '工作台已就绪，可以实时验证 EJS 模板与 Context Compiler 溯源。', messageCount: 1, updatedAtMs: PREVIEW_NOW_MS - 3_600_000, stableChatId: 'chat_haruka_workshop_20261220' },
            messages: [{ id: 'haruka-0', messageId: 0, role: 'assistant', name: 'Haruka · 剧本架构师', content: '工作台已就绪。打开右侧 Provenance 面板即可查看静态前缀缓存边界与世界书 L0/L1/L2 注入分布。', swipes: ['工作台已就绪。打开右侧 Provenance 面板即可查看静态前缀缓存边界与世界书 L0/L1/L2 注入分布。'], swipeId: 0, swipeStateIds: ['st_haruka_01'], swipeReasonings: [null], sendDate: '2026-12-20 18:00', stateId: 'st_haruka_01', hasSandboxHtml: false }],
            states: [{ stateId: 'st_haruka_01', parentStateId: null, runId: null, createdAtMs: PREVIEW_NOW_MS - 3_600_000, variables: { workshopMode: 'strict', targetBudget: 32768 }, sceneWorkingSet: { activeEntities: ['Haruka'] } }],
        }],
    ]);
}

export function createInitialWorldBooks(): Map<string, { meta: NativeWorldBookSummary; entries: NativeWorldEntry[] }> {
    const clocktower: NativeWorldEntry[] = [
        { bookName: '星渊钟楼设定集', uid: 101, displayOrder: 10, comment: '星渊钟楼 · 建筑与停摆事件', keys: ['星渊钟楼', '钟楼', '地下钟摆室'], secondaryKeys: ['十三年前', '停摆'], content: '星渊钟楼建于旧历 412 年，高七层，地下设有三层发条钟摆室。十三年前冬至夜曾发生持续七分钟的全面停摆，随后三页维修日志神秘遗失。', l1Card: '七层古钟楼与地下三层钟摆室；十三年前停摆七分钟，三页关键日志遗失。', l1Source: 'manual', disabled: false, constant: true, position: 0, depth: 4, inclusionGroup: 'clocktower-core', tokenCount: 82 },
        { bookName: '星渊钟楼设定集', uid: 102, displayOrder: 20, comment: '银匙协议 · 怀表钥匙机关', keys: ['怀表钥匙', '银匙', '锁芯', '暗格'], secondaryKeys: ['黄铜怀表'], content: '银匙协议要求双枚校准钥匙在午夜报时前插入钟摆主轴，方可开启密室暗格，读取封存的逆时观测记录。', l1Card: '需在午夜报时前以校准怀表钥匙开启钟摆主轴暗格。', l1Source: 'auto', disabled: false, constant: false, position: 1, depth: 4, inclusionGroup: 'clocktower-relics', tokenCount: 64 },
        { bookName: '星渊钟楼设定集', uid: 103, displayOrder: 30, comment: '记忆沙漏 · 代价机制', keys: ['记忆沙漏', '逆时', '契约'], secondaryKeys: ['林清禾'], content: '动用记忆沙漏回溯场景会将等量个人记忆封存进玻璃砂砾中；林清禾因此对旧日契约保持极端警觉。', l1Card: '逆时回溯需以个人记忆封存为代价，关联林清禾旧日契约。', l1Source: 'auto', disabled: false, constant: false, position: 4, depth: 2, inclusionGroup: 'clocktower-relics', tokenCount: 58 },
        { bookName: '星渊钟楼设定集', uid: 104, displayOrder: 40, comment: '林清禾 · 隐藏守秘誓言', keys: ['林清禾', '守秘研究员', '档案室'], secondaryKeys: ['信赖度'], content: '当调查员信赖度达到 65 以上，林清禾会主动出示钟楼密室图纸并开放螺旋暗梯路线。', l1Card: '信赖度 >= 65 解锁密室图纸与螺旋暗梯路线。', l1Source: 'manual', disabled: false, constant: false, position: 4, depth: 3, inclusionGroup: 'character-arcs', tokenCount: 51 },
    ];
    const veridian: NativeWorldEntry[] = [
        { bookName: 'Orbital Station Veridian', uid: 201, displayOrder: 10, comment: 'Dock Seven · Pressurized Cargo Ring', keys: ['Dock Seven', 'airlock', 'bulkhead'], secondaryKeys: ['manifest'], content: 'Dock Seven handles archival freight pods between Ring Core and deep-orbit relay buoys.', l1Card: 'Archival freight ring; 72h telemetry rotation unless quarantined.', l1Source: 'auto', disabled: false, constant: true, position: 0, depth: 4, inclusionGroup: 'veridian-locations', tokenCount: 49 },
        { bookName: 'Orbital Station Veridian', uid: 202, displayOrder: 20, comment: 'Veridian Concord · Telemetry Mirror', keys: ['Veridian Concord', 'telemetry', 'mirror'], secondaryKeys: ['hash'], content: 'Independent auditors maintain an append-only telemetry mirror that flags any gap longer than four seconds.', l1Card: 'Append-only audit mirror flagging airlock gaps > 4s.', l1Source: 'auto', disabled: false, constant: false, position: 1, depth: 4, inclusionGroup: 'veridian-factions', tokenCount: 41 },
    ];
    return new Map([
        ['星渊钟楼设定集', { meta: { name: '星渊钟楼设定集', displayName: '星渊钟楼设定集', entryCount: clocktower.length, revision: 12, updatedAtMs: PREVIEW_NOW_MS - 300_000 }, entries: clocktower }],
        ['Orbital Station Veridian', { meta: { name: 'Orbital Station Veridian', displayName: 'Orbital Station Veridian', entryCount: veridian.length, revision: 7, updatedAtMs: PREVIEW_NOW_MS - 900_000 }, entries: veridian }],
    ]);
}

export function createInitialStudioFixtures(): {
    presets: NativePresetSummary[];
    scripts: NativeScriptItem[];
    agentProfiles: NativeAgentProfileSummary[];
    agentRuns: NativeAgentRunSummary[];
    agentSessions: NativeAgentSessionSummary[];
    mcpServers: NativeMcpServerSummary[];
    llmConnections: NativeLlmConnectionSummary[];
    syncStatus: NativeSyncStatus;
    settings: NativeSettingsSnapshot;
} {
    return {
        presets: [
            { presetType: 'openai', name: 'TauriTavern RP Narrative v2', rawJson: OPEN_PRESET_JSON, ...extractPresetNumbers(OPEN_PRESET_JSON) },
            { presetType: 'textgenerationwebui', name: 'Deterministic Agentic Studio', rawJson: STUDIO_PRESET_JSON, ...extractPresetNumbers(STUDIO_PRESET_JSON) },
            { presetType: 'instruct', name: 'ChatML Clean RP', rawJson: INSTRUCT_PRESET_JSON, ...extractPresetNumbers(INSTRUCT_PRESET_JSON) },
        ],
        scripts: [
            { id: 'mvu-status-sync', scopeKind: 'global', ownerId: '', name: 'MVU 状态栏同步器', enabled: true, effectiveEnabled: true, content: 'eventOnButton("刷新状态栏", () => triggerSlash("/echo 状态栏已同步"));', contentSha256: 'a94f8c1d7e2b54c093f1a6e8d4b2c1098a7f6e5d4c3b2a1908f7e6d5c4b3a210', approvedSha256: 'a94f8c1d7e2b54c093f1a6e8d4b2c1098a7f6e5d4c3b2a1908f7e6d5c4b3a210', buttonEnabled: true, buttons: [{ name: '刷新状态栏', visible: true }, { name: '记录线索', visible: true }], info: '同步 MVU 分支变量与消息楼层状态卡片。', data: { lastRefreshCount: 3 }, displayOrder: 1, updatedAtMs: PREVIEW_NOW_MS - 180_000 },
            { id: 'dice-fate-roller', scopeKind: 'preset', ownerId: 'TauriTavern RP Narrative v2', name: '命运检定骰子 (1d100)', enabled: true, effectiveEnabled: true, content: 'eventOnButton("检定 1d100", () => insertOrAssignVariables({ lastRoll: 28 }));', contentSha256: 'f31b9e024a7c8d112e5f6a9b0c3d4e5f6a7b8c9d0e1f2a3b4c5d6e7f8a9b0c1d', approvedSha256: null, buttonEnabled: true, buttons: [{ name: '检定 1d100', visible: true }], info: '外部导入的预设级检定脚本，运行前需确认 SHA-256 摘要。', data: {}, displayOrder: 2, updatedAtMs: PREVIEW_NOW_MS - 60_000 },
            { id: 'clocktower-bond-tracker', scopeKind: 'character', ownerId: 'lin-qinghe', name: '钟楼羁绊日志', enabled: true, effectiveEnabled: true, content: 'eventOnButton("查看好感日志", () => insertOrAssignVariables({ bondChecked: true }));', contentSha256: '7c2e4b910f3a8d6e5c1b2a9d8e7f605142332415069788796a5b4c3d2e1f0a9b', approvedSha256: '7c2e4b910f3a8d6e5c1b2a9d8e7f605142332415069788796a5b4c3d2e1f0a9b', buttonEnabled: true, buttons: [{ name: '查看好感日志', visible: true }], info: '角色专属脚本，追踪林清禾好感与支线解锁节点。', data: { milestones: 2 }, displayOrder: 3, updatedAtMs: PREVIEW_NOW_MS - 420_000 },
        ],
        agentProfiles: [
            { id: 'story-director', name: 'Story Director', description: 'Tracks narrative continuity, MVU state transitions, and WorldInfo recall.', enabled: true, modelTarget: 'claude-sonnet-4' },
            { id: 'lore-curator', name: 'Lore Graph Curator', description: 'Distills L1 summary cards and maintains WorldInfo entity graph links.', enabled: true, modelTarget: 'deepseek-v3' },
        ],
        agentRuns: [
            { runId: 'run_20261220_01', profileId: 'story-director', status: 'completed', createdAtMs: PREVIEW_NOW_MS - 120_000, summary: 'Committed st_clocktower_03 with 2 recalled lore entries.' },
            { runId: 'run_20261220_02', profileId: 'lore-curator', status: 'completed', createdAtMs: PREVIEW_NOW_MS - 86_400_000, summary: 'Refreshed L1 cards for Orbital Station Veridian.' },
        ],
        agentSessions: [
            { sessionId: 'session_clocktower_01', title: '钟楼世界书校验会话', updatedAtMs: PREVIEW_NOW_MS - 120_000, messageCount: 4, status: 'idle' },
        ],
        mcpServers: [
            { id: 'mcp-lore-fs', name: 'Local Lore Vault', endpoint: 'http://127.0.0.1:4820/mcp', enabled: true, permissionCount: 6, discoveredToolCount: 6, status: 'active' },
            { id: 'mcp-notes', name: 'Obsidian Graph Bridge', endpoint: 'http://127.0.0.1:4821/mcp', enabled: false, permissionCount: 4, discoveredToolCount: null, status: 'paused' },
        ],
        llmConnections: [
            { id: 'conn-claude', name: 'Anthropic Claude', source: 'claude', apiFormat: null, description: 'Primary narrative streaming profile', endpoint: null, statusLabel: 'Configured' },
            { id: 'conn-deepseek', name: 'DeepSeek Direct', source: 'deepseek', apiFormat: null, description: 'Reasoning and lore distillation', endpoint: null, statusLabel: 'Configured' },
            { id: 'conn-ollama', name: 'Local Ollama', source: 'custom', apiFormat: 'openai_compat', description: 'Offline local preview model', endpoint: 'http://127.0.0.1:11434/v1', statusLabel: 'Configured' },
            { id: 'conn-vertex', name: 'Vertex AI Express', source: 'vertexai', apiFormat: null, description: 'Cloud Vertex route with advanced routing & sourceSpecific hints', endpoint: null, statusLabel: 'Configured' },
        ],
        syncStatus: { lanRunning: true, deviceName: 'TauriTavern Studio', address: '192.168.1.42', port: 18443, syncMode: 'Incremental', pairedDevices: 2, ttSyncConfigured: true, lastSyncAtMs: PREVIEW_NOW_MS - 480_000, queryError: null },
        settings: { perfProfile: 'auto', chatVirtualizationEnabled: true, coldSwipesEnabled: true, codemirrorEditorEnabled: true, generationNotificationsEnabled: true, allowKeysExposure: false },
    };
}

export function createInitialRegexStore(): Record<string, Record<string, unknown>[]> {
    return {
        global: [{ id: 'rx-global-ooc', scriptName: 'Hide OOC Brackets', findRegex: '/\\[OOC:[^\\]]*\\]/gi', replaceString: '', trimStrings: [], placement: [2], disabled: false, markdownOnly: true, promptOnly: false, runOnEdit: false, substituteRegex: 0, minDepth: null, maxDepth: null, scope: 'global' }],
        preset: [{ id: 'rx-preset-heading', scriptName: 'Format Scene Heading', findRegex: '/^##\\s*(.+)$/gm', replaceString: '【$1】', trimStrings: [], placement: [2], disabled: false, markdownOnly: true, promptOnly: false, runOnEdit: false, substituteRegex: 0, minDepth: null, maxDepth: null, scope: 'preset' }],
        scoped: [{ id: 'rx-char-relic', scriptName: 'Highlight Relics', findRegex: '/怀表钥匙/g', replaceString: '「怀表钥匙」', trimStrings: [], placement: [2], disabled: false, markdownOnly: true, promptOnly: false, runOnEdit: false, substituteRegex: 0, minDepth: null, maxDepth: null, scope: 'scoped' }],
    };
}

export function createInitialQuickReplySets(): QuickReplySetItem[] {
    const rawSets: Record<string, unknown>[] = [
        { name: 'CombatQR', version: 2, disableSend: false, qrList: [{ id: 1, label: 'Strike', message: 'Slash!', showLabel: true, icon: 'fa-solid fa-dice-d20', contextList: [{ setName: 'CombatQR', isChained: true }], executeOnStartup: true, automationId: 'auto-combat-01' }, { id: 2, label: 'Inspect', message: '/getvar affection', showLabel: true }] },
        { name: 'ClocktowerRP', version: 2, disableSend: false, qrList: [{ id: 1, label: '查看状态', message: '/echo 好感={{getvar::affection}}', showLabel: true }, { id: 2, label: '深入钟楼', message: '继续沿螺旋暗梯下行，排查发条室。', showLabel: true }] },
    ];
    return rawSets.map(mapQuickReplySet).filter((s): s is QuickReplySetItem => s !== null);
}

export function createPreviewFixtureState(options: { emptyLibrary?: boolean; longChatMessages?: number } = {}): PreviewFixtureState {
    const empty = Boolean(options.emptyLibrary);
    const fixtures = createInitialStudioFixtures();
    const characters = empty ? [] : createInitialCharacters();
    const chats = empty ? new Map<string, PreviewChatBucket>() : createInitialChats(options.longChatMessages);
    const worldBooks = empty ? new Map<string, { meta: NativeWorldBookSummary; entries: NativeWorldEntry[] }>() : createInitialWorldBooks();
    const characterCards = new Map<string, string>();
    for (const c of characters) {
        characterCards.set(c.avatar, buildV2CharacterCardJson({ name: c.name, description: c.description, firstMes: c.firstMes, tags: c.tags, ...(c.worldBook ? { primaryLorebook: c.worldBook } : {}) }));
    }
    const llmConnections = empty ? [] : fixtures.llmConnections;
    const llmConnectionConfigs = new Map<string, LlmConnectionConfig>();
    if (!empty) {
        llmConnectionConfigs.set('conn-claude', { schemaVersion: 1, kind: 'tauritavern.llmConnection', id: 'conn-claude', displayName: 'Anthropic Claude', description: 'Primary narrative streaming profile', provider: { chatCompletionSource: 'claude' }, endpoint: {}, auth: { secretRef: { key: 'api_key_claude', id: 'sec-claude-1', labelSnapshot: 'Anthropic Claude' } }, routing: { reverseProxy: { url: 'https://claude-relay.local/v1' } }, capabilities: { streaming: 'supported', toolCalling: 'supported' } });
        llmConnectionConfigs.set('conn-deepseek', { schemaVersion: 1, kind: 'tauritavern.llmConnection', id: 'conn-deepseek', displayName: 'DeepSeek Direct', description: 'Reasoning and lore distillation', provider: { chatCompletionSource: 'deepseek' }, endpoint: {}, auth: { secretRef: { key: 'api_key_deepseek', id: 'sec-deepseek-1', labelSnapshot: 'DeepSeek Direct' } } });
        llmConnectionConfigs.set('conn-ollama', { schemaVersion: 1, kind: 'tauritavern.llmConnection', id: 'conn-ollama', displayName: 'Local Ollama', description: 'Offline local preview model', provider: { chatCompletionSource: 'custom', customApiFormat: 'openai_compat' }, endpoint: { baseUrl: 'http://127.0.0.1:11434/v1' }, auth: {}, adapterHints: { promptPostProcessing: 'merge', customIncludeHeaders: '{"X-Preview":"1"}', customIncludeBody: '{"seed":42}', customExcludeBody: '["frequency_penalty"]' }, capabilities: { streaming: 'supported', toolCalling: 'supported' } });
        llmConnectionConfigs.set('conn-vertex', { schemaVersion: 1, kind: 'tauritavern.llmConnection', id: 'conn-vertex', displayName: 'Vertex AI Express', description: 'Cloud Vertex route with advanced routing & sourceSpecific hints', provider: { chatCompletionSource: 'vertexai' }, endpoint: { sourceSpecific: { vertexai_auth_mode: 'express', vertexai_region: 'us-central1', vertexai_express_project_id: 'tauritavern-demo' } }, auth: { secretRef: { key: 'api_key_vertexai', id: 'sec-vertex-1', labelSnapshot: 'Vertex AI Express' } }, routing: { reverseProxy: { preset: 'studio-gateway' } }, adapterHints: { promptPostProcessing: 'semi', customIncludeHeaders: '{"X-Vertex-Route":"preview"}' }, capabilities: { streaming: 'supported', toolCalling: 'supported' } });
    }
    const ttSyncServers: TtSyncServerSummary[] = empty ? [] : [{ serverDeviceId: 'tt-srv-studio-01', serverDeviceName: 'Studio Cloud Relay', baseUrl: 'https://sync.tauritavern.local', pairedAtMs: PREVIEW_NOW_MS - 86_400_000, lastSyncMs: PREVIEW_NOW_MS - 480_000 }];
    const lanDevices: LanSyncDeviceSummary[] = empty ? [] : [
        { deviceId: 'lan-dev-ipad', deviceName: 'iPad Pro Studio', lastKnownAddress: '192.168.1.58:18443', pairedAtMs: PREVIEW_NOW_MS - 86_400_000, lastSyncMs: PREVIEW_NOW_MS - 480_000 },
        { deviceId: 'lan-dev-pixel', deviceName: 'Pixel 9 Pro', lastKnownAddress: '192.168.1.74:18443', pairedAtMs: PREVIEW_NOW_MS - 43_200_000, lastSyncMs: null },
    ];
    const scopeStore = new Map<string, { revision: number; variables: Record<string, unknown> }>([
        ['global', { revision: 1, variables: empty ? {} : { studioLocale: 'zh-CN', diceSystem: 'd100', activeCampaign: '星渊钟楼' } }],
    ]);
    for (const bucket of chats.values()) {
        const activeId = resolveActiveStateId(bucket.messages);
        const node = bucket.states.find((s) => s.stateId === activeId) ?? bucket.states[bucket.states.length - 1];
        scopeStore.set(`chat:${bucket.stableChatId}`, { revision: 1, variables: cloneValue(node?.variables ?? {}) });
    }
    return {
        characters, characterCards, chats, worldBooks, rawWorldExtras: new Map(), scopeStore, chatRevisions: new Map(),
        regexStore: empty ? { global: [], preset: [], scoped: [] } : createInitialRegexStore(),
        quickReplySets: empty ? [] : createInitialQuickReplySets(),
        presets: fixtures.presets, scripts: empty ? [] : fixtures.scripts,
        agentProfiles: fixtures.agentProfiles, agentRuns: empty ? [] : fixtures.agentRuns,
        agentSessions: empty ? [] : fixtures.agentSessions, mcpServers: fixtures.mcpServers,
        llmConnections, llmConnectionConfigs,
        secrets: empty ? {} : {
            api_key_claude: [{ id: 'sec-claude-1', value: '*******k9a', label: 'Anthropic Claude', active: true }],
            api_key_deepseek: [{ id: 'sec-deepseek-1', value: '*******d3f', label: 'DeepSeek Direct', active: true }],
            api_key_vertexai: [{ id: 'sec-vertex-1', value: '*******v8q', label: 'Vertex AI Express', active: true }],
        },
        ttSyncServers, lanDevices,
        syncStatus: empty
            ? { lanRunning: false, deviceName: 'TauriTavern Studio', address: null, port: null, syncMode: 'Incremental', pairedDevices: 0, ttSyncConfigured: false, lastSyncAtMs: null, queryError: null, ttSyncServers: [], lanDevices: [] }
            : { ...fixtures.syncStatus, ttSyncServers: cloneValue(ttSyncServers), lanDevices: cloneValue(lanDevices) },
        settings: fixtures.settings, windowSnapshot: null, seq: 1,
    };
}

export function slugifyPreviewAvatar(name: string, existing: NativeCharacterSummary[]): string {
    const base = stripPng(name).trim().toLowerCase().replace(/[^a-z0-9\u4e00-\u9fff_-]+/gu, '-').replace(/^-+|-+$/gu, '') || 'character';
    let candidate = `${base}.png`; let suffix = 1;
    while (existing.some((c) => c.avatar === candidate)) { candidate = `${base}-${suffix}.png`; suffix += 1; }
    return candidate;
}

export function parsePreviewCharacterBytes(fileName: string, bytes: Uint8Array, existing: NativeCharacterSummary[]): { summary: NativeCharacterSummary; cardJson: string } {
    let rawJson = '';
    const isPng = bytes.length >= 8 && bytes[0] === 0x89 && bytes[1] === 0x50 && bytes[2] === 0x4e && bytes[3] === 0x47;
    if (isPng) {
        let pos = 8; const dec = new TextDecoder();
        while (pos + 12 <= bytes.length) {
            const len = (((bytes[pos] ?? 0) << 24) | ((bytes[pos + 1] ?? 0) << 16) | ((bytes[pos + 2] ?? 0) << 8) | (bytes[pos + 3] ?? 0)) >>> 0;
            const type = dec.decode(bytes.subarray(pos + 4, pos + 8));
            if (type === 'tEXt' && pos + 8 + len <= bytes.length) {
                const body = bytes.subarray(pos + 8, pos + 8 + len); const nul = body.indexOf(0);
                const key = nul > 0 ? dec.decode(body.subarray(0, nul)).toLowerCase() : '';
                if ((key === 'ccv3' || key === 'chara') && nul >= 0) {
                    try { rawJson = new TextDecoder().decode(Uint8Array.from(atob(dec.decode(body.subarray(nul + 1))), (ch) => ch.charCodeAt(0))); } catch { /* ignore */ }
                    if (key === 'ccv3' && rawJson) break;
                }
            }
            pos += 12 + len;
        }
    } else rawJson = new TextDecoder().decode(bytes);
    const parsed = rawJson ? decodeJsonPayload(rawJson) : {};
    const data = isRecord(parsed['data']) ? parsed['data'] : parsed;
    const name = asStr(data['name'] ?? parsed['name']).trim() || fileName.replace(/\.(?:png|json)$/iu, '').trim() || 'Imported Character';
    const ext = isRecord(data['extensions']) ? data['extensions'] : null;
    const worldBook = typeof ext?.['world'] === 'string' && ext['world'].trim() ? ext['world'].trim() : null;
    const summary: NativeCharacterSummary = {
        avatar: slugifyPreviewAvatar(name, existing), name, description: asStr(data['description'] ?? parsed['description']),
        firstMes: asStr(data['first_mes'] ?? parsed['first_mes']), tags: asStrArr(data['tags'] ?? parsed['tags']),
        worldBook, chatCount: 0, dateAdded: Date.now(),
    };
    return { summary, cardJson: rawJson.trim().startsWith('{') ? rawJson : buildV2CharacterCardJson({ name, description: summary.description, firstMes: summary.firstMes, tags: summary.tags }) };
}

export function encodePreviewPngWithCard(cardJson: string): Uint8Array {
    const enc = new TextEncoder(); const b64 = btoa(String.fromCharCode(...enc.encode(cardJson)));
    const payload = enc.encode(`chara\0${b64}`); const chunk = new Uint8Array(12 + payload.length);
    new DataView(chunk.buffer).setUint32(0, payload.length); chunk.set(enc.encode('tEXt'), 4); chunk.set(payload, 8);
    const sig = Uint8Array.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
    const iend = Uint8Array.from([0, 0, 0, 0, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82]);
    const out = new Uint8Array(sig.length + chunk.length + iend.length);
    out.set(sig, 0); out.set(chunk, sig.length); out.set(iend, sig.length + chunk.length);
    return out;
}

export function applyPreviewRegexRules(rules: Record<string, unknown>[], input: { text: string; placement?: number; isMarkdown?: boolean; isPrompt?: boolean; depth?: number }): string {
    let text = input.text;
    for (const raw of rules) {
        const rule = mapRegexScriptItem(raw);
        if (rule.disabled || !rule.findRegex) continue;
        if (input.placement !== undefined && rule.placement.length > 0 && !rule.placement.includes(input.placement)) continue;
        const isMd = Boolean(input.isMarkdown); const isPr = Boolean(input.isPrompt);
        if (!((rule.markdownOnly && isMd) || (rule.promptOnly && isPr) || (!rule.markdownOnly && !rule.promptOnly && !isMd && !isPr))) continue;
        if (input.depth !== undefined) {
            if (rule.minDepth !== null && rule.minDepth >= -1 && input.depth < rule.minDepth) continue;
            if (rule.maxDepth !== null && rule.maxDepth >= 0 && input.depth > rule.maxDepth) continue;
        }
        const m = /^\/(.*)\/([gimsuy]*)$/u.exec(rule.findRegex);
        try { text = text.replace(m ? new RegExp(m[1] ?? '', m[2] ?? 'g') : new RegExp(rule.findRegex, 'gu'), rule.replaceString); } catch { /* skip */ }
    }
    return text;
}
