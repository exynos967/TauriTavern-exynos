import type {
    CreateCharacterInput, LanSyncDeviceSummary, LlmConnectionConfig, LlmConnectionSummary,
    QuickReplyEntryItem, QuickReplySetItem, RegexScriptItem, RegexScriptScope,
    SyncActionResult, TtSyncServerSummary,
} from '../clientTypes.ts';
import { asBool, asNum, asStr, asStrArr, decodeJsonPayload, isRecord, rec, recArr } from './mappers.ts';

export const cloneJson = <T,>(v: T): T => JSON.parse(JSON.stringify(v)) as T;

export function secretKeyForChatCompletionSource(source: string): string {
    const normalized = source.trim().toLowerCase();
    return normalized ? `api_key_${normalized}` : 'api_key_custom';
}

export function buildV2CharacterCardJson(input: CreateCharacterInput): string {
    const name = input.name.trim();
    if (!name) throw new Error('Character name is required');
    const description = input.description ?? '';
    const personality = input.personality ?? '';
    const scenario = input.scenario ?? '';
    const firstMes = input.firstMes ?? '';
    const mesExample = input.mesExample ?? '';
    const creatorNotes = input.creatorNotes ?? '';
    const systemPrompt = input.systemPrompt ?? '';
    const tags = input.tags ? input.tags.filter((t) => t.trim().length > 0) : [];
    const extensions = input.primaryLorebook ? { world: input.primaryLorebook } : {};
    return JSON.stringify({
        spec: 'chara_card_v2', spec_version: '2.0',
        name, description, personality, scenario, first_mes: firstMes, mes_example: mesExample,
        creator_notes: creatorNotes, system_prompt: systemPrompt, tags,
        data: {
            name, description, personality, scenario, first_mes: firstMes, mes_example: mesExample,
            creator_notes: creatorNotes, system_prompt: systemPrompt, post_history_instructions: '',
            alternate_greetings: [], tags, creator: '', character_version: '1.0', extensions,
        },
    });
}

export const toRustRegexScope = (scope: RegexScriptScope): 'global' | 'preset' | 'scoped' =>
    (scope === 'character' ? 'scoped' : scope);

export const fromRustRegexScope = (raw: unknown, fallback?: RegexScriptScope): RegexScriptScope | undefined =>
    (raw === 'global' || raw === 'preset' ? raw : (raw === 'scoped' || raw === 'character' ? 'character' : fallback));

export function mapRegexScriptItem(raw: unknown, fallbackScope?: RegexScriptScope): RegexScriptItem {
    const o = rec(raw);
    const scope = fromRustRegexScope(o['scope'], fallbackScope);
    const placement = (Array.isArray(o['placement']) ? o['placement'] : []).filter((n): n is number => typeof n === 'number' && Number.isFinite(n));
    const minDepth = typeof o['minDepth'] === 'number' ? o['minDepth'] : (typeof o['min_depth'] === 'number' ? o['min_depth'] : null);
    const maxDepth = typeof o['maxDepth'] === 'number' ? o['maxDepth'] : (typeof o['max_depth'] === 'number' ? o['max_depth'] : null);
    return {
        id: asStr(o['id']), scriptName: asStr(o['scriptName'] ?? o['script_name']),
        findRegex: asStr(o['findRegex'] ?? o['find_regex']), replaceString: asStr(o['replaceString'] ?? o['replace_string']),
        trimStrings: asStrArr(o['trimStrings'] ?? o['trim_strings']), placement,
        disabled: asBool(o['disabled'], false), markdownOnly: asBool(o['markdownOnly'] ?? o['markdown_only'], false),
        promptOnly: asBool(o['promptOnly'] ?? o['prompt_only'], false), runOnEdit: asBool(o['runOnEdit'] ?? o['run_on_edit'], false),
        substituteRegex: asNum(o['substituteRegex'] ?? o['substitute_regex'], 0), minDepth, maxDepth,
        ...(scope ? { scope } : {}),
    };
}

export const toRustRegexScript = (item: RegexScriptItem): Record<string, unknown> => ({
    id: item.id, scriptName: item.scriptName, findRegex: item.findRegex, replaceString: item.replaceString,
    trimStrings: item.trimStrings, placement: item.placement, disabled: item.disabled,
    markdownOnly: item.markdownOnly, promptOnly: item.promptOnly, runOnEdit: item.runOnEdit,
    substituteRegex: item.substituteRegex, minDepth: item.minDepth, maxDepth: item.maxDepth,
});

export function mapQuickReplyEntry(entry: Record<string, unknown>, idx = 0): QuickReplyEntryItem {
    return {
        id: asNum(entry['id'], idx + 1),
        label: asStr(entry['label']),
        message: asStr(entry['message']),
        ...(typeof entry['title'] === 'string' ? { title: entry['title'] } : {}),
        ...(typeof entry['showLabel'] === 'boolean' ? { showLabel: entry['showLabel'] } : {}),
        ...(typeof entry['preventAutoExecute'] === 'boolean' ? { preventAutoExecute: entry['preventAutoExecute'] } : {}),
        ...(typeof entry['isHidden'] === 'boolean' ? { isHidden: entry['isHidden'] } : {}),
        raw: cloneJson(entry),
    };
}

export function serializeQuickReplyEntry(entry: QuickReplyEntryItem): Record<string, unknown> {
    return {
        ...(isRecord(entry.raw) ? cloneJson(entry.raw) : {}),
        id: entry.id,
        label: entry.label,
        message: entry.message,
        ...(entry.title !== undefined ? { title: entry.title } : {}),
        ...(entry.showLabel !== undefined ? { showLabel: entry.showLabel } : {}),
        ...(entry.preventAutoExecute !== undefined ? { preventAutoExecute: entry.preventAutoExecute } : {}),
        ...(entry.isHidden !== undefined ? { isHidden: entry.isHidden } : {}),
    };
}

export function mapQuickReplySet(raw: unknown): QuickReplySetItem | null {
    const o = isRecord(raw) ? raw : (typeof raw === 'string' ? decodeJsonPayload(raw) : null);
    const name = o ? asStr(o['name']).trim() : '';
    if (!o || !name) return null;
    const qrList: QuickReplyEntryItem[] = recArr(o['qrList']).map((entry, idx) => mapQuickReplyEntry(entry, idx));
    return {
        name, qrList, raw: cloneJson(o),
        ...(typeof o['version'] === 'number' ? { version: o['version'] } : {}),
        ...(typeof o['disableSend'] === 'boolean' ? { disableSend: o['disableSend'] } : {}),
        ...(typeof o['placeBeforeInput'] === 'boolean' ? { placeBeforeInput: o['placeBeforeInput'] } : {}),
        ...(typeof o['injectInput'] === 'boolean' ? { injectInput: o['injectInput'] } : {}),
        ...(typeof o['color'] === 'string' ? { color: o['color'] } : {}),
        ...(typeof o['onlyBorderColor'] === 'boolean' ? { onlyBorderColor: o['onlyBorderColor'] } : {}),
    };
}

export const serializeQuickReplySet = (set: QuickReplySetItem): string => JSON.stringify({
    ...(isRecord(set.raw) ? cloneJson(set.raw) : {}),
    version: set.version ?? 2, name: set.name.trim(), disableSend: set.disableSend ?? false,
    placeBeforeInput: set.placeBeforeInput ?? false, injectInput: set.injectInput ?? false,
    color: set.color ?? '', onlyBorderColor: set.onlyBorderColor ?? false,
    qrList: set.qrList.map(serializeQuickReplyEntry),
});

function mapLlmRouting(raw: unknown): LlmConnectionConfig['routing'] | undefined {
    if (!isRecord(raw)) return undefined;
    const rp = raw['reverseProxy'];
    if (!isRecord(rp)) return undefined;
    if (typeof rp['url'] === 'string' && rp['url'].trim()) {
        return { reverseProxy: { url: rp['url'].trim() } };
    }
    if (typeof rp['preset'] === 'string' && rp['preset'].trim()) {
        return { reverseProxy: { preset: rp['preset'].trim() } };
    }
    return undefined;
}

function mapLlmAdapterHints(raw: unknown): LlmConnectionConfig['adapterHints'] | undefined {
    if (!isRecord(raw)) return undefined;
    const out: NonNullable<LlmConnectionConfig['adapterHints']> = {};
    if (typeof raw['promptPostProcessing'] === 'string' && raw['promptPostProcessing'].trim()) {
        out.promptPostProcessing = raw['promptPostProcessing'];
    }
    if (typeof raw['customIncludeHeaders'] === 'string' && raw['customIncludeHeaders'].trim()) {
        out.customIncludeHeaders = raw['customIncludeHeaders'];
    }
    if (typeof raw['customIncludeBody'] === 'string' && raw['customIncludeBody'].trim()) {
        out.customIncludeBody = raw['customIncludeBody'];
    }
    if (typeof raw['customExcludeBody'] === 'string' && raw['customExcludeBody'].trim()) {
        out.customExcludeBody = raw['customExcludeBody'];
    }
    if (typeof raw['claudePromptCaching'] === 'string' && raw['claudePromptCaching'].trim()) {
        out.claudePromptCaching = raw['claudePromptCaching'];
    }
    if (typeof raw['openaiResponsesMode'] === 'string' && raw['openaiResponsesMode'].trim()) {
        out.openaiResponsesMode = raw['openaiResponsesMode'];
    }
    return Object.keys(out).length > 0 ? out : undefined;
}

function mapLlmCapabilities(raw: unknown): LlmConnectionConfig['capabilities'] | undefined {
    if (!isRecord(raw)) return undefined;
    const out: NonNullable<LlmConnectionConfig['capabilities']> = {};
    if (typeof raw['streaming'] === 'string' && raw['streaming'].trim()) {
        out.streaming = raw['streaming'];
    }
    if (typeof raw['toolCalling'] === 'string' && raw['toolCalling'].trim()) {
        out.toolCalling = raw['toolCalling'];
    }
    return Object.keys(out).length > 0 ? out : undefined;
}

export function toRustLlmConnectionPayload(conn: LlmConnectionConfig): Record<string, unknown> {
    const source = conn.provider.chatCompletionSource.trim();
    const customApiFormat = conn.provider.customApiFormat?.trim();
    const baseUrl = conn.endpoint?.baseUrl?.trim();
    const sourceSpecific = conn.endpoint?.sourceSpecific;
    const secretRef = conn.auth.secretRef;
    const endpoint: Record<string, unknown> = {
        ...(baseUrl ? { baseUrl } : {}),
        ...(isRecord(sourceSpecific) && Object.keys(sourceSpecific).length > 0
            ? { sourceSpecific: cloneJson(sourceSpecific) }
            : {}),
    };
    const routing = mapLlmRouting(conn.routing);
    const adapterHints = mapLlmAdapterHints(conn.adapterHints);
    const capabilities = mapLlmCapabilities(conn.capabilities);
    return {
        schemaVersion: conn.schemaVersion ?? 1, kind: conn.kind ?? 'tauritavern.llmConnection',
        id: conn.id.trim(), displayName: conn.displayName.trim(),
        ...(conn.description?.trim() ? { description: conn.description.trim() } : {}),
        provider: { chatCompletionSource: source, ...(source === 'custom' && customApiFormat ? { customApiFormat } : {}) },
        endpoint,
        auth: secretRef && secretRef.key.trim() && secretRef.id.trim()
            ? {
                secretRef: {
                    key: secretRef.key.trim(),
                    id: secretRef.id.trim(),
                    ...(secretRef.labelSnapshot?.trim() ? { labelSnapshot: secretRef.labelSnapshot.trim() } : {}),
                },
            }
            : {},
        ...(routing ? { routing } : {}),
        ...(adapterHints ? { adapterHints } : {}),
        ...(capabilities ? { capabilities } : {}),
    };
}

export function mapLlmConnectionConfig(raw: unknown): LlmConnectionConfig | null {
    if (!isRecord(raw)) return null;
    const id = asStr(raw['id']).trim();
    if (!id) return null;
    const provider = rec(raw['provider']); const endpoint = rec(raw['endpoint']); const auth = rec(raw['auth']);
    const sref = isRecord(auth['secretRef']) ? auth['secretRef'] : null;
    const fmt = asStr(provider['customApiFormat']).trim(); const baseUrl = asStr(endpoint['baseUrl']).trim();
    const desc = asStr(raw['description']).trim();
    const sspec = isRecord(endpoint['sourceSpecific']) ? endpoint['sourceSpecific'] : undefined;
    const routing = mapLlmRouting(raw['routing']);
    const adapterHints = mapLlmAdapterHints(raw['adapterHints']);
    const capabilities = mapLlmCapabilities(raw['capabilities']);
    return {
        schemaVersion: asNum(raw['schemaVersion'], 1), kind: asStr(raw['kind'], 'tauritavern.llmConnection'),
        id, displayName: asStr(raw['displayName'], id), ...(desc ? { description: desc } : {}),
        provider: { chatCompletionSource: asStr(provider['chatCompletionSource'], 'custom'), ...(fmt ? { customApiFormat: fmt } : {}) },
        endpoint: {
            ...(baseUrl ? { baseUrl } : {}),
            ...(sspec && Object.keys(sspec).length > 0 ? { sourceSpecific: cloneJson(sspec) } : {}),
        },
        auth: sref
            ? {
                secretRef: {
                    key: asStr(sref['key']),
                    id: asStr(sref['id']),
                    ...(typeof sref['labelSnapshot'] === 'string' && sref['labelSnapshot'].trim()
                        ? { labelSnapshot: sref['labelSnapshot'].trim() }
                        : {}),
                },
            }
            : {},
        ...(routing ? { routing } : {}),
        ...(adapterHints ? { adapterHints } : {}),
        ...(capabilities ? { capabilities } : {}),
    };
}

export const llmConfigToSummary = (conn: LlmConnectionConfig): LlmConnectionSummary => ({
    id: conn.id.trim(), name: conn.displayName.trim() || conn.id.trim(),
    source: conn.provider.chatCompletionSource.trim() || 'custom', apiFormat: conn.provider.customApiFormat?.trim() || null,
    description: conn.description?.trim() ?? '', endpoint: conn.endpoint?.baseUrl?.trim() || null, statusLabel: 'Configured',
});

export function toUint8Array(raw: unknown): Uint8Array {
    if (raw instanceof Uint8Array) return raw;
    if (raw instanceof ArrayBuffer) return new Uint8Array(raw);
    if (ArrayBuffer.isView(raw)) return new Uint8Array(raw.buffer, raw.byteOffset, raw.byteLength);
    if (Array.isArray(raw)) return Uint8Array.from(raw.filter((n): n is number => typeof n === 'number'));
    if (typeof raw === 'string') return new TextEncoder().encode(raw);
    if (isRecord(raw) && Array.isArray(raw['data'])) return Uint8Array.from(raw['data'].filter((n): n is number => typeof n === 'number'));
    return new Uint8Array(0);
}

export const normalizeSyncMode = (mode: string): 'Incremental' | 'Mirror' =>
    (mode.trim().toLowerCase() === 'mirror' ? 'Mirror' : 'Incremental');

export function mapSyncJobReport(raw: unknown): SyncActionResult {
    const o = rec(raw); const job = rec(o['job']); const result = rec(o['result']); const summary = rec(result['summary']);
    const rawStatus = asStr(result['status'], 'completed');
    const status: SyncActionResult['status'] = rawStatus === 'failed' || rawStatus === 'remote_request_accepted' ? rawStatus : 'completed';
    const message = typeof result['message'] === 'string' && result['message'].trim() ? result['message'].trim() : null;
    return {
        status, jobId: asStr(job['id']),
        filesTotal: asNum(summary['files_total'] ?? summary['filesTotal'], 0),
        bytesTotal: asNum(summary['bytes_total'] ?? summary['bytesTotal'], 0),
        filesDeleted: asNum(summary['files_deleted'] ?? summary['filesDeleted'], 0),
        message,
    };
}

export const mapTtSyncServers = (raw: unknown): TtSyncServerSummary[] => recArr(raw).map((r) => ({
    serverDeviceId: asStr(r['server_device_id'] ?? r['serverDeviceId']),
    serverDeviceName: asStr(r['server_device_name'] ?? r['serverDeviceName']),
    baseUrl: asStr(r['base_url'] ?? r['baseUrl']),
    pairedAtMs: asNum(r['paired_at_ms'] ?? r['pairedAtMs'], 0),
    lastSyncMs: typeof (r['last_sync_ms'] ?? r['lastSyncMs']) === 'number' ? asNum(r['last_sync_ms'] ?? r['lastSyncMs'], 0) : null,
}));

export const mapLanSyncDevices = (raw: unknown): LanSyncDeviceSummary[] => recArr(raw).map((r) => {
    const addr = r['last_known_address'] ?? r['lastKnownAddress']; const ls = r['last_sync_ms'] ?? r['lastSyncMs'];
    return {
        deviceId: asStr(r['device_id'] ?? r['deviceId']), deviceName: asStr(r['device_name'] ?? r['deviceName']),
        lastKnownAddress: typeof addr === 'string' && addr.trim() ? addr.trim() : null,
        pairedAtMs: asNum(r['paired_at_ms'] ?? r['pairedAtMs'], 0),
        lastSyncMs: typeof ls === 'number' && Number.isFinite(ls) ? ls : null,
    };
});

export const inferCharacterExtension = (fileName: string, bytes: Uint8Array): 'png' | 'json' => {
    const lower = fileName.trim().toLowerCase();
    if (lower.endsWith('.json')) return 'json';
    if (lower.endsWith('.png')) return 'png';
    return bytes.length >= 4 && bytes[0] === 0x89 && bytes[1] === 0x50 && bytes[2] === 0x4e && bytes[3] === 0x47 ? 'png' : 'json';
};
