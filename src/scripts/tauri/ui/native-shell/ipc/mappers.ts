import type {
    NativeAgentRunSummary, NativeAgentSessionSummary, NativeCharacterSummary,
    NativeChatMessage, NativeCompiledPiece, NativeEjsPreviewResult,
    NativeLlmConnectionSummary, NativeMcpServerSummary, NativePresetSummary,
    NativeProvenanceSegment, NativeScriptItem, NativeSettingsSnapshot,
    NativeSyncStatus, NativeTemplateInject, NativeVariableSnapshot,
    NativeWorldEntry, NativeWorldEntryUpsertInput,
} from '../types.ts';

export const HTML_SANDBOX_RE = /<(?:!doctype\s+html|html|style|script|div|iframe)\b/iu;

const VALID_VARIABLE_SCOPES = new Set<TauriTavernHelperVariableScope>([
    'global', 'preset', 'character', 'chat', 'message', 'script', 'extension',
]);

const PRESET_API_ID_MAP: Readonly<Record<string, string>> = {
    openai: 'openai', textgen: 'textgenerationwebui', textgenerationwebui: 'textgenerationwebui',
    kobold: 'kobold', koboldai: 'kobold', koboldhorde: 'kobold', novel: 'novel', novelai: 'novel',
    instruct: 'instruct', context: 'context', sysprompt: 'sysprompt', reasoning: 'reasoning',
};

export const isRecord = (v: unknown): v is Record<string, unknown> =>
    typeof v === 'object' && v !== null && !Array.isArray(v) && !ArrayBuffer.isView(v) && !(v instanceof ArrayBuffer);
export const asStr = (v: unknown, fb = ''): string => (typeof v === 'string' ? v : fb);
export const asNum = (v: unknown, fb = 0): number => (typeof v === 'number' && Number.isFinite(v) ? v : fb);
export const asBool = (v: unknown, fb = false): boolean => (typeof v === 'boolean' ? v : fb);
export const asStrArr = (v: unknown): string[] => (Array.isArray(v) ? v.filter((x): x is string => typeof x === 'string') : []);
export const stripPng = (s: string): string => s.replace(/\.png$/iu, '');
export const rec = (v: unknown): Record<string, unknown> => (isRecord(v) ? v : {});
export const recArr = (v: unknown): Record<string, unknown>[] => (Array.isArray(v) ? v.filter(isRecord) : []);

export function decodeJsonPayload(raw: unknown): Record<string, unknown> {
    let text = '';
    if (typeof raw === 'string') text = raw;
    else if (raw instanceof Uint8Array) text = new TextDecoder().decode(raw);
    else if (raw instanceof ArrayBuffer) text = new TextDecoder().decode(new Uint8Array(raw));
    else if (Array.isArray(raw)) text = new TextDecoder().decode(Uint8Array.from(raw.filter((n): n is number => typeof n === 'number')));
    else if (isRecord(raw)) return raw;
    if (!text.trim()) return {};
    try { const parsed: unknown = JSON.parse(text); return isRecord(parsed) ? parsed : {}; } catch { return {}; }
}

/** Matches Rust `tt_domain::models::chat_state::extract_state_id_from_extra`. */
export function extractStateIdFromExtra(extra: unknown): string | null {
    if (!isRecord(extra)) return null;
    const tt = isRecord(extra['tauritavern']) ? extra['tauritavern'] : null;
    if (!tt) return null;
    const direct = typeof tt['stateId'] === 'string' ? tt['stateId'].trim() : '';
    if (direct) return direct;
    const agent = isRecord(tt['agent']) ? tt['agent'] : null;
    if (!agent) return null;
    const status = typeof agent['persistStateStatus'] === 'string' ? agent['persistStateStatus'].trim() : '';
    if (status === 'not_committed') return null;
    const persistId = typeof agent['persistStateId'] === 'string' ? agent['persistStateId'].trim() : '';
    return persistId || null;
}

export function normalizePresetApiId(presetType: string): string {
    return PRESET_API_ID_MAP[presetType.trim().toLowerCase()] ?? presetType.trim();
}

export function extractPresetNumbers(
    rawJson: string,
): Pick<NativePresetSummary, 'temperature' | 'topP' | 'maxContext' | 'maxTokens'> {
    const obj = decodeJsonPayload(rawJson);
    const num = (keys: string[], fb: number): number => {
        for (const k of keys) { const c = obj[k]; if (typeof c === 'number' && Number.isFinite(c)) return c; }
        return fb;
    };
    return {
        temperature: num(['temperature', 'temp'], 0.8),
        topP: num(['top_p', 'topP'], 0.92),
        maxContext: num(['openai_max_context', 'max_context', 'maxContext'], 32768),
        maxTokens: num(['openai_max_tokens', 'max_tokens', 'maxTokens'], 2048),
    };
}

export function extractPresetsFromSettings(root: Record<string, unknown>): NativePresetSummary[] {
    const out: NativePresetSummary[] = [];
    const pushPairs = (presetType: string, namesKey: string, dataKey: string) => {
        const values: unknown[] = Array.isArray(root[dataKey]) ? root[dataKey] : [];
        asStrArr(root[namesKey]).forEach((name, idx) => {
            if (!name.trim()) return;
            const item: unknown = values[idx];
            const rawJson = typeof item === 'string' ? item : JSON.stringify(item ?? {}, null, 2);
            out.push({ presetType, name, rawJson, ...extractPresetNumbers(rawJson) });
        });
    };
    pushPairs('openai', 'openai_setting_names', 'openai_settings');
    pushPairs('textgenerationwebui', 'textgenerationwebui_preset_names', 'textgenerationwebui_presets');
    pushPairs('kobold', 'koboldai_setting_names', 'koboldai_settings');
    pushPairs('novel', 'novelai_setting_names', 'novelai_settings');
    for (const kind of ['instruct', 'context', 'sysprompt', 'reasoning'] as const) {
        const bucket = Array.isArray(root[kind]) ? root[kind] : [];
        for (const rawItem of bucket) {
            const item = isRecord(rawItem) ? rawItem : (typeof rawItem === 'string' ? decodeJsonPayload(rawItem) : null);
            const name = item ? asStr(item['name']).trim() : '';
            if (!item || !name) continue;
            const rawJson = JSON.stringify(item, null, 2);
            out.push({ presetType: kind, name, rawJson, ...extractPresetNumbers(rawJson) });
        }
    }
    return out;
}

export function mapCharacter(raw: unknown): NativeCharacterSummary {
    const o = rec(raw);
    const cardData = typeof o['json_data'] === 'string' && o['json_data'].trim()
        ? (() => { const card = decodeJsonPayload(o['json_data']); return isRecord(card['data']) ? card['data'] : card; })()
        : null;
    const topExt = isRecord(o['extensions']) ? o['extensions'] : null;
    const cardExt = cardData && isRecord(cardData['extensions']) ? cardData['extensions'] : null;
    const worldBook = typeof topExt?.['world'] === 'string' && topExt['world'].trim()
        ? topExt['world'].trim()
        : (typeof cardExt?.['world'] === 'string' && cardExt['world'].trim() ? cardExt['world'].trim() : null);
    const topTags = asStrArr(o['tags']);
    const explicitChatCount = o['chat_count'] ?? o['chatCount'];
    return {
        avatar: asStr(o['avatar']),
        name: asStr(o['name']) || asStr(cardData?.['name']) || 'Unnamed',
        description: asStr(o['description']) || asStr(cardData?.['description']),
        firstMes: asStr(o['first_mes']) || asStr(cardData?.['first_mes']),
        tags: topTags.length > 0 ? topTags : asStrArr(cardData?.['tags']),
        worldBook,
        chatCount: typeof explicitChatCount === 'number' && Number.isFinite(explicitChatCount) ? explicitChatCount : null,
        dateAdded: asNum(o['date_added'], Date.now()),
    };
}

export function mapChatWindowFloor(raw: unknown, fallbackMessageId: number): NativeChatMessage {
    const o = rec(raw);
    const messageId = asNum(o['messageId'] ?? o['message_id'], fallbackMessageId);
    const content = asStr(o['content'] ?? o['mes']);
    const rawSwipes = asStrArr(o['swipes']);
    const swipes = rawSwipes.length > 0 ? rawSwipes : [content];
    const swipeId = Math.min(Math.max(0, asNum(o['swipeId'] ?? o['swipe_id'], 0)), swipes.length - 1);
    const isSystem = asBool(o['isSystem'] ?? o['is_system'], false);
    const rawRole = asStr(o['role']).trim().toLowerCase();
    const role: NativeChatMessage['role'] = rawRole === 'user' || rawRole === 'system' || rawRole === 'assistant'
        ? rawRole
        : (isSystem ? 'system' : (asBool(o['is_user'], false) ? 'user' : 'assistant'));
    const rawStateId = o['stateId'] ?? o['state_id'];
    const stateId = typeof rawStateId === 'string' && rawStateId.trim() ? rawStateId.trim() : extractStateIdFromExtra(o['extra']);
    const reasoning = typeof o['reasoning'] === 'string' && o['reasoning'].trim() ? o['reasoning'] : undefined;
    const toOptStrList = (v: unknown): Array<string | null> | undefined =>
        (Array.isArray(v) ? v.map((item) => (typeof item === 'string' && item.trim() ? item : null)) : undefined);
    const swipeStateIds = toOptStrList(o['swipeStateIds'] ?? o['swipe_state_ids']);
    const swipeReasonings = toOptStrList(o['swipeReasonings'] ?? o['swipe_reasonings']);
    return {
        id: asStr(o['id'], `floor-${messageId}`), messageId, role, name: asStr(o['name'], role === 'user' ? 'User' : 'Assistant'),
        content, ...(reasoning !== undefined ? { reasoning } : {}), swipes, swipeId,
        ...(swipeStateIds !== undefined ? { swipeStateIds } : {}), ...(swipeReasonings !== undefined ? { swipeReasonings } : {}),
        sendDate: asStr(o['sendDate'] ?? o['send_date']), isSystem, stateId, hasSandboxHtml: HTML_SANDBOX_RE.test(content),
    };
}

export function normalizeProvenanceSegment(raw: string): NativeProvenanceSegment {
    const t = raw.trim();
    if (t === 'static_prefix' || t === 'staticPrefix') return 'static_prefix';
    if (t === 'ephemeral_tail' || t === 'ephemeralTail') return 'ephemeral_tail';
    return 'history';
}

function extractViewMessagePreview(msg: Record<string, unknown> | undefined): string {
    if (!msg) return '';
    return recArr(msg['parts']).map((pt) => (typeof pt['text'] === 'string' ? pt['text'].trim() : '')).filter(Boolean).join(' ').trim().slice(0, 200);
}

export function mapProvenancePieces(
    provenance: Record<string, unknown>,
    viewMessages: Record<string, unknown>[] = [],
): NativeCompiledPiece[] {
    return recArr(provenance['pieces']).map((p): NativeCompiledPiece => {
        const sourceKind = asStr(p['sourceKind'] ?? p['source_kind']);
        const msgIdx = typeof p['messageIndex'] === 'number' && Number.isInteger(p['messageIndex']) ? p['messageIndex'] : undefined;
        const preview = typeof p['preview'] === 'string' && p['preview'].trim()
            ? p['preview'].trim()
            : (typeof p['content'] === 'string' && p['content'].trim()
                ? p['content'].trim().slice(0, 200)
                : (msgIdx !== undefined ? extractViewMessagePreview(viewMessages[msgIdx]) : ''));
        return {
            label: asStr(p['label'], asStr(p['identifier'])),
            segment: normalizeProvenanceSegment(asStr(p['segment'], 'history')),
            ...(sourceKind ? { sourceKind } : {}),
            tokens: asNum(p['tokens'], 0),
            preview,
        };
    });
}

export function mapEjsPreviewResult(res: Record<string, unknown>): NativeEjsPreviewResult {
    const mutations = recArr(res['mutations']).map((m) => ({ scope: asStr(m['scope'], 'chat'), key: asStr(m['key']), value: m['nextValue'] ?? m['value'] }));
    const injects: NativeTemplateInject[] = recArr(res['injects']).map((inj) => {
        const source = typeof inj['source'] === 'string' && inj['source'].trim() ? inj['source'].trim() : undefined;
        return {
            id: asStr(inj['id']), content: asStr(inj['content']), role: asStr(inj['role'], 'system'),
            priority: asNum(inj['priority'], 0), staticPrefix: asBool(inj['staticPrefix'] ?? inj['static_prefix'], false),
            persistent: asBool(inj['persistent'], false), ...(source !== undefined ? { source } : {}),
        };
    });
    const rawDur = res['durationMs'] ?? res['duration_ms'];
    const durationMs = typeof rawDur === 'number' && Number.isFinite(rawDur) ? rawDur : undefined;
    return {
        renderedText: asStr(res['rendered'] ?? res['renderedText']),
        ...(durationMs !== undefined ? { durationMs } : {}),
        diagnostics: asStrArr(res['errors'] ?? res['diagnostics']),
        ...(Array.isArray(res['injects']) ? { injects } : {}),
        mutations,
    };
}

export function mapContextPreviewResult(res: Record<string, unknown>): NativeEjsPreviewResult {
    const prov = rec(res['provenance']);
    const pieces = mapProvenancePieces(prov, recArr(rec(rec(res['view'])['request'])['messages']));
    const tplTrace = rec(prov['templateTrace']);
    const wiTrace = rec(prov['worldInfoTrace']);
    return {
        renderedText: asStr(res['requestReadable']),
        diagnostics: [...asStrArr(tplTrace['errors']), ...asStrArr(wiTrace['diagnostics'])],
        mutations: recArr(tplTrace['mutations']).map((m) => ({ scope: asStr(m['scope'], 'chat'), key: asStr(m['key']), value: m['nextValue'] ?? m['value'] })),
        compiledPieces: pieces,
        totalTokens: asNum(prov['totalTokens'], pieces.reduce((s, p) => s + p.tokens, 0)),
    };
}

export function mapMcpServer(raw: Record<string, unknown>, fallbackId = ''): NativeMcpServerSummary {
    const state = asStr(raw['state'], 'paused');
    const perms = isRecord(raw['toolPermissions']) ? raw['toolPermissions'] : null;
    const rawDisc = raw['discoveredToolCount'];
    return {
        id: asStr(raw['id'], fallbackId), name: asStr(raw['displayName'], asStr(raw['id'], fallbackId)),
        endpoint: asStr(raw['endpoint']), enabled: state === 'active',
        permissionCount: perms ? Object.keys(perms).length : 0,
        discoveredToolCount: typeof rawDisc === 'number' && Number.isFinite(rawDisc) ? rawDisc : (Array.isArray(raw['tools']) ? raw['tools'].length : null),
        status: state,
    };
}

export function mapLlmConnection(raw: Record<string, unknown>): NativeLlmConnectionSummary {
    const fmt = raw['customApiFormat'];
    return {
        id: asStr(raw['id']), name: asStr(raw['displayName'], asStr(raw['id'])),
        source: asStr(raw['chatCompletionSource'], 'custom'),
        apiFormat: typeof fmt === 'string' && fmt.trim() ? fmt.trim() : null,
        description: asStr(raw['description']), endpoint: null, statusLabel: 'Configured',
    };
}

export function mapSyncStatus(lanRaw: unknown, devicesRaw: unknown, ttRaw: unknown, queryError: string | null): NativeSyncStatus {
    const lan = rec(lanRaw);
    const devices = recArr(devicesRaw);
    let lastSyncAtMs: number | null = null;
    for (const dev of devices) {
        const ts = dev['last_sync_ms'] ?? dev['lastSyncMs'];
        if (typeof ts === 'number' && Number.isFinite(ts) && (lastSyncAtMs === null || ts > lastSyncAtMs)) lastSyncAtMs = ts;
    }
    const addr = lan['address'];
    const port = lan['port'];
    const mode = lan['sync_mode'] ?? lan['syncMode'];
    return {
        lanRunning: asBool(lan['running'] ?? lan['is_running'], false),
        deviceName: asStr(lan['device_name'] ?? lan['deviceName']),
        address: typeof addr === 'string' && addr.trim() ? addr.trim() : null,
        port: typeof port === 'number' && Number.isFinite(port) ? port : null,
        syncMode: typeof mode === 'string' && mode.trim() ? mode.trim() : null,
        pairedDevices: devices.length, ttSyncConfigured: Array.isArray(ttRaw) && ttRaw.length > 0, lastSyncAtMs, queryError,
    };
}

export function isNotFoundError(err: unknown): boolean {
    if (isRecord(err)) {
        if ('NotFound' in err || 'notFound' in err || err['status'] === 404 || err['status'] === '404') return true;
        const code = asStr(err['code'] ?? err['kind']).toLowerCase();
        if (code === 'not_found' || code === 'notfound' || code === 'enoent') return true;
    }
    const msg = err instanceof Error ? err.message : (typeof err === 'string' ? err : (isRecord(err) ? JSON.stringify(err) : ''));
    return /\b(?:not\s*found|notfound|404|enoent)\b/iu.test(msg);
}

export function mapVariableSnapshot(raw: unknown, fallbackScope: TauriTavernHelperVariableScope = 'chat'): NativeVariableSnapshot {
    const o = rec(raw);
    const rawScope = asStr(o['scope']) as TauriTavernHelperVariableScope;
    const scope: TauriTavernHelperVariableScope = VALID_VARIABLE_SCOPES.has(rawScope) ? rawScope : fallbackScope;
    const rawStateId = o['stateId'] ?? o['state_id'];
    const rawMsg = o['resolvedMessageId'] ?? o['resolved_message_id'];
    const rawSw = o['resolvedSwipeId'] ?? o['resolved_swipe_id'];
    return {
        scope, scopeKey: asStr(o['scopeKey'] ?? o['scope_key']), revision: asNum(o['revision'], 0),
        variables: rec(o['variables']), stateId: typeof rawStateId === 'string' && rawStateId.trim() ? rawStateId.trim() : null,
        ...(typeof rawMsg === 'number' && Number.isFinite(rawMsg) ? { resolvedMessageId: rawMsg } : (rawMsg === null ? { resolvedMessageId: null } : {})),
        ...(typeof rawSw === 'number' && Number.isFinite(rawSw) ? { resolvedSwipeId: rawSw } : (rawSw === null ? { resolvedSwipeId: null } : {})),
    };
}

export function extractSseDelta(rawChunk: string): { text: string; reasoning: string } {
    const parseOne = (payload: string): { text: string; reasoning: string } => {
        const trimmed = payload.trim();
        if (!trimmed || trimmed === '[DONE]') return { text: '', reasoning: '' };
        try {
            const p = rec(JSON.parse(trimmed));
            const choices = Array.isArray(p['choices']) ? p['choices'] : [];
            const delta = isRecord(choices[0]) && isRecord(choices[0]['delta']) ? choices[0]['delta'] : null;
            if (delta) return { text: asStr(delta['content']), reasoning: asStr(delta['reasoning_content'] ?? delta['reasoning']) };
            const claude = isRecord(p['delta']) ? p['delta'] : null;
            if (claude) return { text: asStr(claude['text']), reasoning: asStr(claude['thinking']) };
            return { text: asStr(p['delta']), reasoning: '' };
        } catch { return { text: '', reasoning: '' }; }
    };
    if (!rawChunk.includes('\n')) return parseOne(rawChunk.startsWith('data:') ? rawChunk.slice(5) : rawChunk);
    let text = ''; let reasoning = '';
    for (const line of rawChunk.split(/\r?\n/u)) {
        const s = line.trim();
        if (!s.startsWith('data:')) continue;
        const part = parseOne(s.slice(5));
        text += part.text; reasoning += part.reasoning;
    }
    return { text, reasoning };
}

export function mapWorldEntry(raw: unknown, fallbackBook = ''): NativeWorldEntry {
    const o = rec(raw);
    const src = asStr(o['l1Source'] ?? o['l1_source'], 'auto');
    return {
        bookName: asStr(o['bookName'] ?? o['book_name'], fallbackBook), uid: asNum(o['uid'], 0),
        displayOrder: asNum(o['displayOrder'] ?? o['display_order'], 0), comment: asStr(o['comment']),
        keys: asStrArr(o['keys'] ?? o['key']), secondaryKeys: asStrArr(o['secondaryKeys'] ?? o['secondary_keys'] ?? o['keysecondary']),
        content: asStr(o['content']), l1Card: asStr(o['l1Card'] ?? o['l1_card']), l1Source: src === 'manual' || src === 'llm' ? src : 'auto',
        disabled: asBool(o['disabled'], false), constant: asBool(o['constant'], false), position: asNum(o['position'], 0),
        depth: asNum(o['depth'], 4), inclusionGroup: asStr(o['inclusionGroup'] ?? o['inclusion_group']), tokenCount: asNum(o['tokenCount'] ?? o['token_count'], 0),
    };
}

export function toRustWorldEntryPayload(bookName: string, input: NativeWorldEntryUpsertInput, prev: Record<string, unknown> | null): Record<string, unknown> {
    const keys = input.keys.slice();
    return {
        ...(prev ?? {}), bookName, entryKey: asStr(prev?.['entryKey'], String(input.uid)), uid: input.uid,
        displayOrder: input.displayOrder ?? asNum(prev?.['displayOrder'], input.uid), comment: input.comment, content: input.content,
        contentSha256: asStr(prev?.['contentSha256']), tokenCount: Math.max(1, Math.ceil(input.content.length / 3.5)),
        l0Line: asStr(prev?.['l0Line'], (input.comment || keys[0] || String(input.uid)).slice(0, 80)),
        l1Card: input.l1Card ?? asStr(prev?.['l1Card'], input.content.slice(0, 140)), l1Source: input.l1Source ?? asStr(prev?.['l1Source'], 'manual'),
        l1ContentSha256: asStr(prev?.['l1ContentSha256']), disabled: input.disabled ?? asBool(prev?.['disabled'], false),
        constant: input.constant ?? asBool(prev?.['constant'], false), vectorized: asBool(prev?.['vectorized'], false),
        selective: asBool(prev?.['selective'], false), selectiveLogic: prev?.['selectiveLogic'] ?? 'AndAny', keys, keysText: keys.join(', '),
        secondaryKeys: input.secondaryKeys ?? asStrArr(prev?.['secondaryKeys']), position: input.position ?? asNum(prev?.['position'], 0),
        depth: input.depth ?? asNum(prev?.['depth'], 4), role: asNum(prev?.['role'], 0), outletName: asStr(prev?.['outletName']),
        probability: asNum(prev?.['probability'], 100), useProbability: asBool(prev?.['useProbability'], true),
        ignoreBudget: asBool(prev?.['ignoreBudget'], false), excludeRecursion: asBool(prev?.['excludeRecursion'], false),
        preventRecursion: asBool(prev?.['preventRecursion'], false), delayUntilRecursion: asNum(prev?.['delayUntilRecursion'], 0),
        inclusionGroup: input.inclusionGroup ?? asStr(prev?.['inclusionGroup']), groupOverride: asBool(prev?.['groupOverride'], false),
        groupWeight: asNum(prev?.['groupWeight'], 100), triggers: asStrArr(prev?.['triggers']), decorators: asStrArr(prev?.['decorators']),
        matchSourcesMask: asNum(prev?.['matchSourcesMask'], 0), extraRawJson: asStr(prev?.['extraRawJson'], '{}'), updatedAtMs: Date.now(),
    };
}

export function mapScript(raw: unknown): NativeScriptItem {
    const o = rec(raw);
    const rawScope = asStr(o['scopeKind'] ?? o['scope_kind'], 'global');
    const buttons = recArr(o['buttons']).map((b) => ({ name: asStr(b['name']), visible: b['visible'] !== false })).filter((b) => b.name);
    const approved = o['approvedSha256'] ?? o['approved_sha256'];
    return {
        id: asStr(o['id']), scopeKind: rawScope === 'preset' || rawScope === 'character' ? rawScope : 'global',
        ownerId: asStr(o['ownerId'] ?? o['owner_id']), name: asStr(o['name'], asStr(o['id'])), enabled: asBool(o['enabled'], false),
        effectiveEnabled: o['effectiveEnabled'] !== false && o['effective_enabled'] !== false && asBool(o['enabled'], false),
        content: asStr(o['content']), contentSha256: asStr(o['contentSha256'] ?? o['content_sha256']),
        approvedSha256: typeof approved === 'string' && approved.length > 0 ? approved : null,
        buttonEnabled: asBool(o['buttonEnabled'] ?? o['button_enabled'], false), buttons, info: asStr(o['info']),
        ...(isRecord(o['data']) ? { data: o['data'] } : {}),
        displayOrder: asNum(o['displayOrder'] ?? o['display_order'], 0), updatedAtMs: asNum(o['updatedAtMs'] ?? o['updated_at_ms'], Date.now()),
    };
}

export function mapSettingsSnapshot(s: Record<string, unknown>): NativeSettingsSnapshot {
    return {
        perfProfile: asStr(s['perf_profile'], 'auto'), chatVirtualizationEnabled: asBool(s['chat_virtualization_enabled'], true),
        coldSwipesEnabled: asBool(s['cold_swipes_enabled'], true), codemirrorEditorEnabled: asBool(s['codemirror_editor_enabled'], true),
        generationNotificationsEnabled: asBool(s['generation_notifications_enabled'], true), allowKeysExposure: asBool(s['allow_keys_exposure'], false),
    };
}

export function mapAgentSession(raw: Record<string, unknown>, activeStatus?: string): NativeAgentSessionSummary {
    const tsRaw = raw['lastUsedAt'] ?? raw['updatedAt'] ?? raw['createdAt'];
    const updatedAtMs = typeof raw['updatedAtMs'] === 'number' ? raw['updatedAtMs'] : (typeof tsRaw === 'string' ? (Date.parse(tsRaw) || Date.now()) : Date.now());
    return { sessionId: asStr(raw['id'] ?? raw['sessionId']), title: asStr(raw['title']).trim() || 'Untitled Session', updatedAtMs, messageCount: asNum(raw['messageCount'], 0), status: activeStatus ?? asStr(raw['status'], 'idle') };
}

export function mapAgentRun(raw: Record<string, unknown>, fallbackProfile = 'session'): NativeAgentRunSummary {
    const tsRaw = raw['createdAt'];
    const createdAtMs = typeof raw['createdAtMs'] === 'number' ? raw['createdAtMs'] : (typeof tsRaw === 'string' ? (Date.parse(tsRaw) || Date.now()) : Date.now());
    const status = asStr(raw['status'], 'unknown');
    return { runId: asStr(raw['runId']), profileId: asStr(raw['profileId'], fallbackProfile), status, createdAtMs, summary: asStr(raw['summary']) || `${asStr(raw['generationType'], 'session')} · ${status}` };
}
